#!/usr/bin/env bash
# Print the absolute path of THE single Arch .pkg.tar.zst in a directory, or
# fail naming exactly what was found instead.
#
# Mirror of resolve-one-deb.sh for the Arch Linux package produced alongside
# the .deb by linux/scripts/build-deb.sh. `--arch` narrows to
# `*-<arch>.pkg.tar.zst` (using Arch arch names: x86_64, aarch64).
#
# Usage:
#   ./linux/scripts/resolve-one-arch.sh out
#   ./linux/scripts/resolve-one-arch.sh out --arch x86_64
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=linux/scripts/_common.sh
. "${SCRIPT_DIR}/_common.sh"

USAGE="usage: $(basename "$0") <dir> [--arch <x86_64|aarch64>]"
usage() { printf '%s\n' "${USAGE}"; }

dir=""
arch=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --arch)
      [ "$#" -ge 2 ] || { usage >&2; die "--arch requires a value"; }
      [ -n "$2" ] || { usage >&2; die "--arch requires a non-empty value"; }
      arch="$2"
      shift 2
      ;;
    -*)
      usage >&2
      die "unknown flag: $1"
      ;;
    *)
      [ -z "${dir}" ] || { usage >&2; die "unexpected extra argument: $1"; }
      dir="$1"
      shift
      ;;
  esac
done

[ -n "${dir}" ] || { usage >&2; die "missing <dir>"; }
[ -d "${dir}" ] || die "not a directory: ${dir}"

abs_dir="$(cd "${dir}" && pwd)"

shopt -s nullglob
if [ -n "${arch}" ]; then
  pkgs=("${abs_dir}"/*-"${arch}".pkg.tar.zst)
  what="*-${arch}.pkg.tar.zst"
else
  pkgs=("${abs_dir}"/*.pkg.tar.zst)
  what="*.pkg.tar.zst"
fi

if [ "${#pkgs[@]}" -ne 1 ]; then
  die "expected exactly one ${what} in ${abs_dir}, found ${#pkgs[@]}: ${pkgs[*]:-none}"
fi

printf '%s\n' "${pkgs[0]}"
