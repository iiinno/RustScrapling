#!/bin/sh
# Build a minimal, position-independent static libxml2 archive (D-004) into a
# non-system prefix so `LIBXML2_STATIC=1 PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig"`
# produces a self-contained RustScrapling binary with zero runtime `libxml2.so`
# or `libicuuc.so` SONAME dependency.
#
# Usage:
#   sh scripts/build_static_libxml2.sh [PREFIX]
#
# Defaults PREFIX to "${PWD}/target/libxml2-static".
set -eu

VERSION="2.14.6"
MAJOR_MINOR="2.14"
TARBALL="libxml2-${VERSION}.tar.xz"
URL="https://download.gnome.org/sources/libxml2/${MAJOR_MINOR}/${TARBALL}"
EXPECTED_SHA256="7ce458a0affeb83f0b55f1f4f9e0e55735dbfc1a9de124ee86fb4a66b597203a"

PREFIX="${1:-${PWD}/target/libxml2-static}"
case "$PREFIX" in
  /*) ;;
  *) PREFIX="${PWD}/${PREFIX}" ;;
esac

if [ -f "${PREFIX}/lib/libxml2.a" ] && [ -f "${PREFIX}/lib/pkgconfig/libxml-2.0.pc" ]; then
  echo "build_static_libxml2.sh: reusing existing static libxml2 ${VERSION} at ${PREFIX}"
  exit 0
fi

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "build_static_libxml2.sh: sha256sum or shasum is required" >&2
    exit 1
  fi
}

jobs() {
  if command -v nproc >/dev/null 2>&1; then
    nproc
  elif command -v sysctl >/dev/null 2>&1; then
    sysctl -n hw.ncpu
  else
    echo 2
  fi
}

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "build_static_libxml2.sh: downloading ${TARBALL}"
curl --proto '=https' --tlsv1.2 -fsSL -o "${WORK}/${TARBALL}" "${URL}"
ACTUAL_SHA256="$(sha256_of "${WORK}/${TARBALL}")"
if [ "${ACTUAL_SHA256}" != "${EXPECTED_SHA256}" ]; then
  echo "build_static_libxml2.sh: SHA-256 mismatch: expected ${EXPECTED_SHA256}, got ${ACTUAL_SHA256}" >&2
  exit 1
fi

tar -xJf "${WORK}/${TARBALL}" -C "${WORK}"
SRC="${WORK}/libxml2-${VERSION}"
mkdir -p "${PREFIX}"

# Keep iconv enabled where libc provides it (glibc on Linux, libiconv on macOS),
# and disable ICU/zlib/lzma/python/modules so no extra shared library leaks into
# the final binary.
(
  cd "${SRC}"
  CFLAGS="-fPIC -O2" ./configure \
    --prefix="${PREFIX}" \
    --disable-shared \
    --enable-static \
    --without-python \
    --without-icu \
    --without-zlib \
    --without-lzma \
    --without-http \
    --without-catalog \
    --without-debug \
    --without-modules \
    --without-readline \
    --without-history \
    --with-html \
    --with-output \
    --with-push \
    --with-sax1 \
    --with-xpath \
    --with-xptr >/dev/null
  make -j"$(jobs)" >/dev/null
  make install >/dev/null
)

# Ensure no stray `.so` / `.dylib` can be picked up accidentally.
rm -f "${PREFIX}"/lib/libxml2.so* "${PREFIX}"/lib/libxml2*.dylib "${PREFIX}"/lib/libxml2.la

echo "build_static_libxml2.sh: installed static libxml2 ${VERSION} -> ${PREFIX}"
ls -lh "${PREFIX}/lib/libxml2.a"
echo "Export before building:"
echo "  export LIBXML2_STATIC=1"
echo "  export PKG_CONFIG_PATH=\"${PREFIX}/lib/pkgconfig\""
