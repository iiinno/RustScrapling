#!/bin/sh
# Install RustScrapling from a GitHub Release (Linux x86_64/arm64, macOS arm64)
# and optionally install Obscura (default browser) and Chrome for Testing
# (Cloudflare tier). Writes only under your home directory; never uses sudo.
#
#   curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh -s -- --no-browser
#   curl -fsSL https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.sh | sh -s -- --with-chrome
#
# Flags:
#   --no-browser          Skip installing Obscura (~75 MB); HTTP/PDF/MCP still work
#   --with-chrome         Also install Chrome for Testing (Cloudflare challenges)
#   --version <TAG>       Release tag such as v0.1.1 (default: latest)
#   --dir <PATH>          Installation directory (default: ~/.local/bin)
#   -h, --help            Print this help and exit
#
# Environment:
#   RUSTSCRAPLING_VERSION           release tag such as v0.1.1 (default: latest)
#   RUSTSCRAPLING_INSTALL_DIR       where the binary goes (default: ~/.local/bin)
#   RUSTSCRAPLING_SKIP_BROWSER      set to 1 to skip Obscura installation
#   RUSTSCRAPLING_WITH_CHROME       set to 1 to also install Chrome for Testing
#   RUSTSCRAPLING_RELEASE_BASE_URL  replaces .../RustScrapling/releases (mirror, tests)
#
# The archive is checked against the release's SHA256SUMS, and the binary must
# run on this machine, before anything is put in place.
set -eu

fail() {
  echo "install.sh: $*" >&2
  exit 1
}

usage() {
  sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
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

is_truthy() {
  case "${1:-}" in
    1|true|TRUE|yes|YES) return 0 ;;
    *) return 1 ;;
  esac
}

print_path_hint() {
  dir="$1"
  case ":$PATH:" in
    *":$dir:"*) return 0 ;;
  esac
  shell_name=$(basename "${SHELL:-sh}")
  echo ""
  echo "Add $dir to your PATH to run \`rustscrapling\` (or short alias \`rscr\`):"
  case "$shell_name" in
    zsh)
      echo "  echo 'export PATH=\"$dir:\$PATH\"' >> ~/.zshrc && . ~/.zshrc"
      ;;
    bash)
      echo "  echo 'export PATH=\"$dir:\$PATH\"' >> ~/.bashrc && . ~/.bashrc"
      ;;
    fish)
      echo "  fish_add_path \"$dir\""
      ;;
    *)
      echo "  export PATH=\"$dir:\$PATH\""
      ;;
  esac
}

main() {
  version=${RUSTSCRAPLING_VERSION:-latest}
  directory=${RUSTSCRAPLING_INSTALL_DIR:-$HOME/.local/bin}
  skip_browser=0
  with_chrome=0
  if is_truthy "${RUSTSCRAPLING_SKIP_BROWSER:-}"; then
    skip_browser=1
  fi
  if is_truthy "${RUSTSCRAPLING_WITH_CHROME:-}"; then
    with_chrome=1
  fi

  while [ $# -gt 0 ]; do
    case "$1" in
      --no-browser)
        skip_browser=1
        shift
        ;;
      --with-chrome)
        with_chrome=1
        shift
        ;;
      --version)
        [ $# -ge 2 ] || fail "--version requires a tag argument (e.g. v0.1.1)"
        version="$2"
        shift 2
        ;;
      --version=*)
        version="${1#--version=}"
        shift
        ;;
      --dir)
        [ $# -ge 2 ] || fail "--dir requires a directory path"
        directory="$2"
        shift 2
        ;;
      --dir=*)
        directory="${1#--dir=}"
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        fail "unknown argument: $1 (try --help)"
        ;;
    esac
  done

  os=$(uname -s)
  arch=$(uname -m)
  case "$os/$arch" in
    Linux/x86_64|Linux/amd64) target=x86_64-unknown-linux-gnu ;;
    Linux/aarch64|Linux/arm64) target=aarch64-unknown-linux-gnu ;;
    Darwin/arm64|Darwin/aarch64) target=aarch64-apple-darwin ;;
    *) fail "no release binary is published for $os/$arch; build from source (see README.md)" ;;
  esac
  command -v curl >/dev/null 2>&1 || fail "curl is required"
  command -v tar >/dev/null 2>&1 || fail "tar is required"

  releases=${RUSTSCRAPLING_RELEASE_BASE_URL:-https://github.com/iiinno/RustScrapling/releases}
  releases=${releases%/}
  if [ "$version" = latest ]; then
    sums_url="$releases/latest/download/SHA256SUMS"
  else
    sums_url="$releases/download/$version/SHA256SUMS"
  fi

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  trap 'exit 1' HUP INT TERM

  download "$sums_url" "$work/SHA256SUMS" ||
    fail "could not download $sums_url (check network connectivity or RUSTSCRAPLING_VERSION)"
  archive=$(awk -v suffix="-$target.tar.gz" '
    { name = $2; sub(/^\*/, "", name) }
    index(name, "rustscrapling-v") == 1 && substr(name, length(name) - length(suffix) + 1) == suffix { print name; exit }
  ' "$work/SHA256SUMS")
  [ -n "$archive" ] || fail "release ($version) publishes no archive for $target; try the latest release or build from source (see README.md)"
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
    fail "the downloaded binary does not run on this system (see error above; check glibc version or build from source); nothing was installed"
  }

  mkdir -p "$directory"
  # Copy next to the destination first, so the replacement is atomic.
  cp "$work/$member" "$directory/.rustscrapling.new"
  chmod 0755 "$directory/.rustscrapling.new"
  mv -f "$directory/.rustscrapling.new" "$directory/rustscrapling"
  echo "Installed $(cat "$work/version") to $directory/rustscrapling"
  if [ -e "$directory/rscr" ] && [ ! -L "$directory/rscr" ]; then
    echo "Note: $directory/rscr already exists and is not a symlink; keeping existing file." >&2
  else
    rm -f "$directory/.rscr.new"
    ln -s rustscrapling "$directory/.rscr.new"
    mv -f "$directory/.rscr.new" "$directory/rscr"
    echo "Installed short alias $directory/rscr -> rustscrapling"
  fi

  if [ "$skip_browser" -eq 0 ]; then
    "$directory/rustscrapling" install obscura ||
      fail "rustscrapling is installed, but Obscura is not; fix the error above and run: $directory/rustscrapling install obscura"
  else
    echo "Skipped Obscura installation (--no-browser). Run \`rustscrapling install obscura\` later to enable browser rendering."
  fi

  if [ "$with_chrome" -eq 1 ]; then
    "$directory/rustscrapling" install chrome ||
      fail "rustscrapling is installed, but Chrome for Testing is not; run: $directory/rustscrapling install chrome"
  fi

  print_path_hint "$directory"
  echo ""
  echo "Quick check:"
  echo "  rustscrapling doctor   # or: rscr doctor"
  echo "  rscr auto https://example.com --format md"
}

main "$@"
