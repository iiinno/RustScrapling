#!/bin/sh
# Install RustScrapling from a GitHub Release (Linux x86_64) and then Obscura,
# its default browser. Writes only under your home directory; never uses sudo.
#
#   curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh
#
# Environment:
#   RUSTSCRAPLING_VERSION           release tag such as v0.1.0 (default: latest)
#   RUSTSCRAPLING_INSTALL_DIR       where the binary goes (default: ~/.local/bin)
#   RUSTSCRAPLING_RELEASE_BASE_URL  replaces .../RustScrapling/releases (mirror, tests)
#
# The archive is checked against the release's SHA256SUMS, and the binary must
# run on this machine, before anything is put in place.
set -eu

fail() {
  echo "install.sh: $*" >&2
  exit 1
}

download() {
  # HTTPS only, unless a mirror was named explicitly.
  if [ -n "${RUSTSCRAPLING_RELEASE_BASE_URL:-}" ]; then
    curl -fsSL -o "$2" "$1"
  else
    curl --proto '=https' --tlsv1.2 -fsSL -o "$2" "$1"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    fail "sha256sum or shasum is required to verify the download"
  fi
}

main() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os/$arch" in
    Linux/x86_64) target=x86_64-unknown-linux-gnu ;;
    *) fail "no release binary is published for $os/$arch; build from source (see README.md)" ;;
  esac
  command -v curl >/dev/null 2>&1 || fail "curl is required"
  command -v tar >/dev/null 2>&1 || fail "tar is required"

  releases=${RUSTSCRAPLING_RELEASE_BASE_URL:-https://github.com/iiinno/RustScrapling/releases}
  releases=${releases%/}
  version=${RUSTSCRAPLING_VERSION:-latest}
  if [ "$version" = latest ]; then
    sums_url="$releases/latest/download/SHA256SUMS"
  else
    sums_url="$releases/download/$version/SHA256SUMS"
  fi

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' HUP INT TERM

  download "$sums_url" "$work/SHA256SUMS" ||
    fail "could not download $sums_url (is there a published release? binaries are available once v0.1.0 is published)"
  archive=$(awk -v suffix="-$target.tar.gz" '
    { name = $2; sub(/^\*/, "", name) }
    index(name, "rustscrapling-v") == 1 && substr(name, length(name) - length(suffix) + 1) == suffix { print name; exit }
  ' "$work/SHA256SUMS")
  [ -n "$archive" ] || fail "SHA256SUMS lists no archive for $target"
  case "$archive" in
    */*) fail "unexpected archive name in SHA256SUMS: $archive" ;;
  esac
  expected=$(awk -v name="$archive" '{ n = $2; sub(/^\*/, "", n) } n == name { print $1; exit }' "$work/SHA256SUMS")
  # Take the archive from the release the list names, even if "latest" moves.
  tag=${archive#rustscrapling-}
  tag=${tag%-"$target".tar.gz}
  if [ "$version" != latest ] && [ "$tag" != "$version" ]; then
    fail "release $version lists an archive of $tag"
  fi

  echo "Downloading $archive"
  download "$releases/download/$tag/$archive" "$work/$archive" || fail "could not download $archive"
  actual=$(sha256_of "$work/$archive")
  [ "$actual" = "$expected" ] ||
    fail "SHA-256 mismatch for $archive: expected $expected, got $actual; nothing was installed"

  member="${archive%.tar.gz}/rustscrapling"
  tar -xzf "$work/$archive" -C "$work" "$member" || fail "$archive does not contain $member"
  "$work/$member" --version >"$work/version" 2>"$work/error" || {
    cat "$work/error" >&2
    fail "the downloaded binary does not run here (it needs glibc 2.39 or newer and libxml2.so.2, as on Ubuntu 24.04); nothing was installed"
  }

  directory=${RUSTSCRAPLING_INSTALL_DIR:-$HOME/.local/bin}
  mkdir -p "$directory"
  # Copy next to the destination first, so the replacement is atomic.
  cp "$work/$member" "$directory/.rustscrapling.new"
  chmod 0755 "$directory/.rustscrapling.new"
  mv -f "$directory/.rustscrapling.new" "$directory/rustscrapling"
  echo "Installed $(cat "$work/version") to $directory/rustscrapling"

  "$directory/rustscrapling" install obscura ||
    fail "rustscrapling is installed, but Obscura is not; fix the error above and run: $directory/rustscrapling install obscura"

  case ":$PATH:" in
    *":$directory:"*) ;;
    *) echo "Add $directory to your PATH to run \`rustscrapling\`." ;;
  esac
}

main "$@"
