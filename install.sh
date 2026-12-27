#!/bin/sh
# Installs the latest arig release to ~/.local/bin, or to
# ARIG_INSTALL_DIR if set.
set -eu

main() {
    base="https://github.com/cienvita/arig/releases/latest/download"
    dir="${ARIG_INSTALL_DIR:-$HOME/.local/bin}"

    case "$(uname -s)" in
        Linux) os=unknown-linux-musl ;;
        Darwin) os=apple-darwin ;;
        *) fail "unsupported OS: $(uname -s)" ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "unsupported architecture: $(uname -m)" ;;
    esac
    asset="arig-$arch-$os"

    mkdir -p "$dir"
    # Same directory as the destination, so the final mv is a rename.
    tmp=$(mktemp -d "$dir/.arig.XXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM

    curl -fsSL -o "$tmp/$asset" "$base/$asset"
    curl -fsSL -o "$tmp/$asset.sha256" "$base/$asset.sha256"
    if command -v sha256sum > /dev/null; then
        (cd "$tmp" && sha256sum -c "$asset.sha256" > /dev/null) || fail "checksum mismatch"
    else
        (cd "$tmp" && shasum -a 256 -c "$asset.sha256" > /dev/null) || fail "checksum mismatch"
    fi

    chmod 755 "$tmp/$asset"
    version=$("$tmp/$asset" --version)
    mv -f "$tmp/$asset" "$dir/arig"
    echo "installed $version to $dir/arig"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) echo "note: $dir is not on your PATH" ;;
    esac
}

fail() {
    echo "arig install: $1" >&2
    exit 1
}

main
