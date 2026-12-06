#!/usr/bin/env bash
# Verify the Roost Arch .pkg.tar.zst payload, metadata, and (on x86_64 hosts
# with Docker) full pacman dependency closure in a clean archlinux:latest
# container.
#
# Mirrors verify-deb-closure.sh for the Arch Linux package: proves that every
# declared Arch dependency exists in official repos, installs cleanly via
# `pacman -U`, resolves every dlopen'd graphics/input shared library via
# `ldconfig`, and that the packaged binaries execute against Arch's glibc.
#
# On non-x86_64 hosts (e.g. ubuntu-24.04-arm), Docker Hub's official
# `archlinux:latest` image is x86_64-only, so this script validates the
# archive structure, .PKGINFO fields, and payload paths directly without
# launching an x86_64 container.
#
# Usage:
#   ./linux/scripts/verify-arch-closure.sh out/roost-0.2.0-1-x86_64.pkg.tar.zst
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=linux/scripts/_common.sh
. "${SCRIPT_DIR}/_common.sh"

USAGE="usage: $(basename "$0") <pkg.tar.zst-path>"
usage() { printf '%s\n' "${USAGE}"; }

pkg=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      usage >&2
      die "unknown flag: $1"
      ;;
    *)
      [ -z "${pkg}" ] || { usage >&2; die "unexpected extra argument: $1"; }
      pkg="$1"
      shift
      ;;
  esac
done

[ -n "${pkg}" ] || { usage >&2; die "missing <pkg.tar.zst-path>"; }
[ -f "${pkg}" ] || die "package not found: ${pkg}"

pkg_dir="$(cd "$(dirname "${pkg}")" && pwd)"
pkg_base="$(basename "${pkg}")"
pkg_abs="${pkg_dir}/${pkg_base}"

# ---- 1. Archive & .PKGINFO validation (all architectures) ------------------

echo "==> Inspecting Arch package payload and .PKGINFO: ${pkg_base}"
if command -v bsdtar >/dev/null 2>&1; then
  pkginfo="$(bsdtar -xOf "${pkg_abs}" .PKGINFO)"
  file_list="$(bsdtar -tf "${pkg_abs}")"
else
  pkginfo="$(tar --zstd -xOf "${pkg_abs}" .PKGINFO)"
  file_list="$(tar --zstd -tf "${pkg_abs}")"
fi

grep -q '^pkgname = roost$' <<<"${pkginfo}" || die ".PKGINFO missing 'pkgname = roost'"
for dep in glibc gcc-libs ttf-dejavu libxkbcommon libxkbcommon-x11 wayland libx11 libxcb libxcursor libxi libglvnd; do
  grep -q "^depend = ${dep}$" <<<"${pkginfo}" || die ".PKGINFO missing 'depend = ${dep}'"
done
for path in \
  usr/bin/roost \
  usr/bin/roostctl \
  usr/bin/roost-session \
  usr/share/applications/ai.stridelabs.Roost.desktop \
  usr/share/icons/hicolor/256x256/apps/roost.png \
  usr/share/icons/hicolor/512x512/apps/roost.png; do
  grep -qx "${path}" <<<"${file_list}" || die "Arch package missing expected path: ${path}"
done
echo "    OK: .PKGINFO and payload paths verified"

# ---- 2. Clean archlinux:latest closure check (x86_64 hosts) ----------------

host_arch="$(uname -m)"
if [ "${host_arch}" != "x86_64" ]; then
  echo "==> Skipping archlinux:latest container check on ${host_arch} (official image is x86_64-only)"
  exit 0
fi

command -v docker >/dev/null 2>&1 || die "docker is required for Arch closure check on x86_64"

echo "==> Verifying pacman -U dependency closure in clean archlinux:latest"
docker run --rm \
  -v "${pkg_dir}:/pkg:ro" \
  archlinux:latest \
  bash -euo pipefail -c '
    pkg_base="$1"
    pacman -Sy --noconfirm >/dev/null
    pacman -U --noconfirm "/pkg/${pkg_base}"

    for bin in /usr/bin/roost /usr/bin/roostctl /usr/bin/roost-session; do
      test -x "${bin}" || { echo "missing executable ${bin}" >&2; exit 1; }
    done

    /usr/bin/roostctl --version
    /usr/bin/roost-session --version

    # Assert every dlopen runtime library resolved by the declared Arch depends.
    ld_cache="$(ldconfig -p)"
    for lib in \
      libxkbcommon.so.0 \
      libxkbcommon-x11.so.0 \
      libwayland-client.so.0 \
      libwayland-egl.so.1 \
      libX11.so.6 \
      libX11-xcb.so.1 \
      libxcb.so.1 \
      libXcursor.so.1 \
      libXi.so.6 \
      libEGL.so.1; do
      grep -q "${lib}" <<<"${ld_cache}" || {
        echo "missing runtime library in ldconfig cache: ${lib}" >&2
        exit 1
      }
    done
    echo "OK: Arch dependency closure and runtime libraries verified"
  ' _ "${pkg_base}"
