#!/bin/sh
# What building, testing and packaging the app on Fedora needs, for the builder image and CI.
set -eu
dnf -y install \
    gcc gcc-c++ make cmake git perl pkgconf-pkg-config curl tar xz \
    libxkbcommon-devel libxkbcommon-x11-devel wayland-devel libxcb-devel \
    dbus-devel dbus-daemon fontconfig-devel openssl-devel \
    vulkan-loader mesa-vulkan-drivers \
    python3 rpm-build desktop-file-utils
dnf clean all

ZIG_VERSION=0.17.1
case "$(uname -m)" in
    x86_64)
        ZIG_ARCH=x86_64-linux
        ZIG_SHA256=3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a
        ;;
    aarch64)
        ZIG_ARCH=aarch64-linux
        ZIG_SHA256=a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795
        ;;
    *)
        echo "unsupported architecture for Zig: $(uname -m)" >&2
        exit 1
        ;;
esac
ZIG_DIR="zig-${ZIG_ARCH}-${ZIG_VERSION}"
ZIG_TARBALL="/tmp/${ZIG_DIR}.tar.xz"
curl -fsSL "https://ziglang.org/download/${ZIG_VERSION}/${ZIG_DIR}.tar.xz" -o "${ZIG_TARBALL}"
echo "${ZIG_SHA256}  ${ZIG_TARBALL}" | sha256sum -c -
rm -rf /usr/local/lib/zig
mkdir -p /usr/local/lib/zig
tar -xJf "${ZIG_TARBALL}" -C /usr/local/lib/zig --strip-components=1
ln -sf /usr/local/lib/zig/zig /usr/local/bin/zig
rm -f "${ZIG_TARBALL}"
