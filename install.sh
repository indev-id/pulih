#!/bin/sh
# Installs pulih, or updates it to the latest release.
#
#   curl -fsSL https://raw.githubusercontent.com/indev-id/pulih/main/install.sh | sh
#
# Settings, as environment variables of `sh`:
#   PULIH_VERSION      release to install, e.g. v0.1.0 [default: the latest]
#   PULIH_INSTALL_DIR  folder for the program [default: ~/.local/bin]
#
# Nothing else is changed, and no administrator rights are needed.
set -eu

# Everything is in functions, so an interrupted download of this script does nothing.
fail() {
    echo "error: $*" >&2
    exit 1
}

has() {
    command -v "$1" >/dev/null 2>&1
}

download() {
    if has curl; then
        curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"
    elif has wget; then
        wget -q -O "$2" "$1"
    else
        fail "curl or wget is needed"
    fi
}

checksum() {
    if has sha256sum; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif has shasum; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    else
        fail "sha256sum or shasum is needed to verify the download"
    fi
}

target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        arm64 | aarch64) arch=aarch64 ;;
        *) fail "there is no program for $arch; see the README for other ways to install" ;;
    esac
    case "$os" in
        Linux) echo "$arch-unknown-linux-musl" ;;
        Darwin)
            # A terminal under Rosetta claims to be an Intel Mac.
            if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        *) fail "there is no installer for $os; download the program from https://github.com/indev-id/pulih/releases" ;;
    esac
}

main() {
    version=${PULIH_VERSION:-latest}
    if [ -n "${PULIH_INSTALL_DIR:-}" ]; then
        directory=$PULIH_INSTALL_DIR
    else
        directory=${HOME:?is not set; set PULIH_INSTALL_DIR}/.local/bin
    fi
    releases=https://github.com/indev-id/pulih/releases
    case "$version" in
        latest) base=$releases/latest/download ;;
        v*) base=$releases/download/$version ;;
        *) base=$releases/download/v$version ;;
    esac

    target=$(target)
    archive=pulih-$target.tar.gz
    temporary=$(mktemp -d)
    trap 'rm -rf "$temporary"' EXIT
    trap 'exit 1' HUP INT TERM

    echo "Downloading pulih ($version) for $target"
    download "$base/$archive" "$temporary/$archive" ||
        fail "cannot download $base/$archive"
    download "$base/SHA256SUMS" "$temporary/SHA256SUMS" ||
        fail "cannot download $base/SHA256SUMS"
    expected=$(awk -v name="$archive" '$2 == name { print $1 }' "$temporary/SHA256SUMS")
    [ -n "$expected" ] || fail "SHA256SUMS does not mention $archive"
    actual=$(checksum "$temporary/$archive")
    [ "$expected" = "$actual" ] || fail "the checksum of $archive is wrong; nothing was installed"

    tar -xzf "$temporary/$archive" -C "$temporary"
    program=$temporary/pulih-$target/pulih
    chmod 755 "$program"
    installed=$("$program" --version) || fail "the program does not run on this computer"

    mkdir -p "$directory"
    # Renaming replaces a running program safely; copying over it does not.
    cp "$program" "$directory/.pulih-new"
    mv -f "$directory/.pulih-new" "$directory/pulih"
    echo "Installed $installed to $directory/pulih"

    case ":$PATH:" in
        *":$directory:"*) echo "Start with: pulih init" ;;
        *)
            echo
            echo "$directory is not in your PATH. Add this line to the file your shell reads"
            echo "at start, such as ~/.zshrc or ~/.bashrc, and open a new terminal:"
            echo
            echo "  export PATH=\"$directory:\$PATH\""
            ;;
    esac
}

main "$@"
