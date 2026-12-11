#!/bin/sh
# Install Crucible Playbooks, the desktop app, from a GitHub release: the newest, the version
# given (`sh install-desktop.sh 0.6.1`), or the nightly build of main (`sh install-desktop.sh
# nightly`). On an Apple silicon Mac it unpacks the app into $APPS (default /Applications); on
# Fedora it installs the RPM with dnf.
#
#   curl -fsSL https://raw.githubusercontent.com/neuralmagic/crucible/main/scripts/install-desktop.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/neuralmagic/crucible/main/scripts/install-desktop.sh | sh -s nightly
set -eu

repo=neuralmagic/crucible
app="Crucible Playbooks.app"

die() {
    echo "install-desktop: $*" >&2
    exit 1
}

case "${1:-}" in
nightly)
    tag=nightly
    ;;
"")
    tag=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" |
        sed -n 's/^ *"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$tag" ] || die "could not read the newest release of $repo"
    ;;
*)
    tag="v${1#v}"
    ;;
esac
version=${tag#v}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Download one asset of the release and check it against the .sha256 published beside it.
fetch() {
    url="https://github.com/$repo/releases/download/$tag/$1"
    curl -fL --progress-bar -o "$tmp/$1" "$url" ||
        die "$tag has no $1 (see https://github.com/$repo/releases/tag/$tag)"
    curl -fsSL -o "$tmp/$1.sha256" "$url.sha256" || die "$tag has no $1.sha256"
    (cd "$tmp" && verify "$1.sha256" >/dev/null) || die "$1 does not match its checksum"
}

# The nightly's asset whose name matches the extended regex $1.
nightly() {
    name=$(curl -fsSL "https://api.github.com/repos/$repo/releases/tags/nightly" |
        sed -n 's/^ *"name": *"\([^"]*\)".*/\1/p' | grep -E "^$1\$" | head -n 1)
    [ -n "$name" ] || die "the nightly has no build for this machine (see https://github.com/$repo/releases/tag/nightly)"
    echo "$name"
}

case "$(uname -s)" in
Darwin)
    [ "$(uname -m)" = arm64 ] || die "the macOS app is built for Apple silicon only"
    verify() { shasum -a 256 -c "$1"; }
    if [ "$tag" = nightly ]; then
        zip=$(nightly 'Crucible-Playbooks-nightly-[0-9]+-[0-9a-f]+-aarch64-apple-darwin\.zip')
    else
        zip="Crucible-Playbooks-$tag-aarch64-apple-darwin.zip"
    fi
    fetch "$zip"
    apps="${APPS:-/Applications}"
    osascript -e 'quit app "Crucible Playbooks"' >/dev/null 2>&1 || true
    rm -rf "${apps:?}/$app"
    ditto -x -k "$tmp/$zip" "$apps"
    xattr -dr com.apple.quarantine "$apps/$app" 2>/dev/null || true
    # The binaries link Homebrew libraries (OpenSSL) and do not launch without them.
    formulae=$(LC_ALL=C grep -aoh '/opt/homebrew/opt/[^/]*/lib/' "$apps/$app/Contents/MacOS/"* |
        sed 's|/opt/homebrew/opt/\([^/]*\)/lib/|\1|' | sort -u)
    if [ -n "$formulae" ]; then
        command -v brew >/dev/null ||
            die "Crucible Playbooks $version needs Homebrew's $(echo "$formulae" | paste -sd ' ' -); install Homebrew (https://brew.sh) and rerun"
        for formula in $formulae; do
            brew list "$formula" >/dev/null 2>&1 || brew install "$formula"
        done
    fi
    echo "Installed Crucible Playbooks $version in $apps. Open it with: open '$apps/$app'"
    ;;
Linux)
    # shellcheck source=/dev/null
    [ -r /etc/os-release ] && . /etc/os-release
    [ "${ID:-}" = fedora ] || die "the Linux build is an RPM for Fedora; this is ${ID:-an unknown distribution}"
    arch=$(uname -m)
    case "$arch" in
    x86_64 | aarch64) ;;
    *) die "there is no RPM for $arch" ;;
    esac
    verify() { sha256sum -c "$1"; }
    if [ "$tag" = nightly ]; then
        rpm=$(nightly "crucible-playbooks-[0-9.]+\\.[0-9a-f]+-1\\.fc45\\.$arch\\.rpm")
    else
        rpm="crucible-playbooks-$version-1.fc45.$arch.rpm"
    fi
    fetch "$rpm"
    if [ "$(id -u)" -eq 0 ]; then
        dnf install -y "$tmp/$rpm"
    else
        sudo dnf install -y "$tmp/$rpm"
    fi
    echo "Installed Crucible Playbooks $version. Open it from the app grid, or run crucible-playbooks."
    ;;
*)
    die "no desktop build for $(uname -s); see https://github.com/$repo/releases"
    ;;
esac
