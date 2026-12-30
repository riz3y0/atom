#!/bin/sh
# Install a tagged Atom release without sudo or shell profile edits.
set -eu

install_atom() (
    version=v0.3.14
    base="https://github.com/riz3y0/atom/releases/download/$version"
    os=$(uname -s)
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=arm64 ;;
        armv7l | armv7 | armv8l) arch=armv7 ;;
        riscv64) arch=riscv64 ;;
        *) arch=$(uname -m) ;;
    esac
    # Termux runs on Android's libc: Linux builds there can't resolve DNS.
    if [ "$os" = Linux ]; then
        case "${PREFIX:-}" in
            *com.termux*) os=Android ;;
            *) [ "$(uname -o 2>/dev/null)" != Android ] || os=Android ;;
        esac
    fi
    # A shell under Rosetta reports x86_64 on Apple silicon.
    if [ "$os-$arch" = Darwin-x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then
        arch=arm64
    fi
    case "$os-$arch" in
        Linux-x86_64) asset=atom-linux-x86_64 ;;
        Linux-arm64) asset=atom-linux-arm64 ;;
        Linux-armv7) asset=atom-linux-armv7 ;;
        Linux-riscv64) asset=atom-linux-riscv64 ;;
        Android-arm64) asset=atom-android-arm64 ;;
        Darwin-arm64) asset=atom-macos-arm64 ;;
        Darwin-x86_64) asset=atom-macos-x86_64 ;;
        FreeBSD-x86_64) asset=atom-freebsd-x86_64 ;;
        *) echo "No binary for $os $arch. Build from source with cargo install --locked --path ." >&2; exit 1 ;;
    esac
    if [ "$os" = Android ] && [ -n "${PREFIX:-}" ] && [ -d "$PREFIX/bin" ]; then
        default_dir=$PREFIX/bin
    else
        default_dir=$HOME/.local/bin
    fi
    dir=${ATOM_INSTALL_DIR:-"$default_dir"}
    case "$dir" in /*) ;; *) echo "ATOM_INSTALL_DIR must be an absolute path" >&2; exit 1 ;; esac
    mkdir -p "$dir"
    if [ -d "$dir/atom" ]; then echo "$dir/atom is a directory" >&2; exit 1; fi
    tmp=$(mktemp -d "$dir/.atom.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    for file in SHA256SUMS SHA256SUMS.sig "$asset"; do
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 "$base/$file" -o "$tmp/$file"
    done
    # The public half of atom's release key.
    cat > "$tmp/key.pem" <<'KEY'
-----BEGIN PUBLIC KEY-----
MIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEAzYpDvBko8ouUXBcBnFhK
bckwq5I63msfOO2W0f6Q31sa+nJPPGSlmWZLKnbWJbJG2rhHnl4VxtjMLHlmY3IA
PqQdAlDH5d+kIkdsORf2auBQEzuZ7WOl2b+acDMkCUCxdK+XnQA5o8u6cy1kiPl8
aVLPc5Lz0Hx+xETFiblNW+d9net1KpRhHBoyvXO0VS0oRD1XSiWr90kHbhGthrDJ
hhQfCvcfCXk5hvfraD/a7wqKigpTtYFGhEjjO5kuj2FntjfggTIxIy0+H90gpjI3
FnRO0p3hGeN+3mHiRPo2VRY9XVfFUMpwYKIQCB3flscl8oaq7LTeKfZevUqhl8X8
BkooFUl5Q/mOw3wRplmkDaBp1GuUKAnlmOQO3kZ7z+12WzOUzX1wu9zzf+UaqWw+
+R94fjnsSAdGugd81txOSHPo5V7cTduIuARC99RDi/aDOwtT+GrNc8uuGkrJHgUz
+GftApptL1MA/YIgggiaNjKOydVm3SxP3KormbRbtYL/AgMBAAE=
-----END PUBLIC KEY-----
KEY
    if command -v openssl >/dev/null; then
        openssl dgst -sha256 -verify "$tmp/key.pem" -signature "$tmp/SHA256SUMS.sig" "$tmp/SHA256SUMS" >/dev/null 2>&1 || {
            echo "SHA256SUMS isn't signed by Atom's release key. Installation stopped." >&2
            exit 1
        }
    else
        echo "openssl isn't installed: checking the checksum, but not the release signature." >&2
    fi
    expected=$(awk -v file="$asset" '$2 == file { print $1 }' "$tmp/SHA256SUMS")
    if command -v sha256sum >/dev/null; then
        digest=$(sha256sum < "$tmp/$asset")
    elif command -v shasum >/dev/null; then
        digest=$(shasum -a 256 < "$tmp/$asset")
    else
        digest=$(sha256 -q < "$tmp/$asset")
    fi
    if [ -z "$expected" ] || [ "${digest%% *}" != "$expected" ]; then
        echo "Checksum mismatch for $asset. Installation stopped." >&2
        exit 1
    fi
    chmod 755 "$tmp/$asset"
    [ "$("$tmp/$asset" --version)" = "atom ${version#v}" ] || {
        echo "Atom $version could not run on this system." >&2
        exit 1
    }
    mv -f "$tmp/$asset" "$dir/atom"
    printf 'Installed atom %s in %s\n' "$version" "$dir"
    case ":${PATH:-}:" in
        *":$dir:"*) ;;
        *) printf 'Add %s to PATH before starting Atom.\n' "$dir" ;;
    esac
    printf 'Run atom login, then run atom in your project.\n'
)
install_atom
