#!/bin/sh
# Install a tagged Atom release without sudo or shell profile edits.
set -eu

install_atom() (
    version=v0.1.0
    base="https://github.com/riz3y0/atom/releases/download/$version"
    dir=${ATOM_INSTALL_DIR:-"$HOME/.local/bin"}
    case "$dir" in /*) ;; *) echo "ATOM_INSTALL_DIR must be an absolute path" >&2; exit 1 ;; esac
    case "$(uname -s)-$(uname -m)" in
        Linux-x86_64) asset=atom-linux-x86_64 ;;
        Darwin-arm64) asset=atom-macos-arm64 ;;
        *) echo "No binary for this platform. Build from source with cargo install --locked --path ." >&2; exit 1 ;;
    esac
    mkdir -p "$dir"
    if [ -d "$dir/atom" ]; then echo "$dir/atom is a directory" >&2; exit 1; fi
    tmp=$(mktemp -d "$dir/.atom.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    for file in SHA256SUMS "$asset"; do
        curl --proto '=https' --proto-redir '=https' -fsSL --retry 3 "$base/$file" -o "$tmp/$file"
    done
    expected=$(awk -v file="$asset" '$2 == file { print $1 }' "$tmp/SHA256SUMS")
    if command -v sha256sum >/dev/null; then
        digest=$(sha256sum < "$tmp/$asset")
    else
        digest=$(shasum -a 256 < "$tmp/$asset")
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
