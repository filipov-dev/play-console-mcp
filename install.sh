#!/bin/sh
# Installer for play-console-mcp (Linux and macOS).
#
#   curl -fsSL https://codeload.github.com/filipov-dev/play-console-mcp/tar.gz/refs/heads/install | tar -xzO | sh
#   ... | tar -xzO | sh -s -- --version v0.1.0 --prefix "$HOME/.local"
#
# Downloads the release archive for this OS and CPU, verifies it against the
# release SHA256SUMS, and installs the `play-console-mcp` binary into
# ~/.local/bin (or <prefix>/bin, or --bin-dir). No sudo. Running it again
# updates the binary in place.
#
# The list of releases (archive links and checksums) is filled in by the
# release pipeline in the copy published on the `install` branch. A copy
# without the list (for example, from the main branch) downloads that branch
# to read it.
set -eu

REPO_URL="https://github.com/filipov-dev/play-console-mcp"
INSTALLER_URL="https://codeload.github.com/filipov-dev/play-console-mcp/tar.gz/refs/heads/install"
BIN_NAME="play-console-mcp"

# Release list: "<tag> <asset name> <sha256 or -> <url>" per line, newest
# release first. Filled in by the release pipeline; keep the markers.
# @@RELEASES_BEGIN@@
RELEASES='
v0.5.0 play-console-mcp-v0.5.0-macos-universal.tar.gz f969b65ecff08b76f5fca1587746e11f5530e9aa256dc19621100b2a8deb1d21 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.5.0/play-console-mcp-v0.5.0-macos-universal.tar.gz
v0.5.0 play-console-mcp-v0.5.0-linux-x86_64.tar.gz e15d0a1213678cdf70fd51f329d01e05352ddc856e569055b211926d598aa2bf https://github.com/filipov-dev/play-console-mcp/releases/download/v0.5.0/play-console-mcp-v0.5.0-linux-x86_64.tar.gz
v0.5.0 play-console-mcp-v0.5.0-linux-aarch64.tar.gz 2d93d27adbdd92741ff104a5a5f687bddda06efc758801224c5439f1342e6a12 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.5.0/play-console-mcp-v0.5.0-linux-aarch64.tar.gz
v0.5.0 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.5.0/SHA256SUMS
v0.4.2 play-console-mcp-v0.4.2-macos-universal.tar.gz 8d190335401b34bf758d175def82096df3ea240d9290c12baced4c872b05231d https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.2/play-console-mcp-v0.4.2-macos-universal.tar.gz
v0.4.2 play-console-mcp-v0.4.2-linux-x86_64.tar.gz ca7fde47fe8c35799ecee4c559a9c8d943e17f901e5718fd091a99da572c1410 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.2/play-console-mcp-v0.4.2-linux-x86_64.tar.gz
v0.4.2 play-console-mcp-v0.4.2-linux-aarch64.tar.gz cc646013c201a6b2b29a7eb9a78d59ade56d50d92518f907762a6cd0801c3d34 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.2/play-console-mcp-v0.4.2-linux-aarch64.tar.gz
v0.4.2 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.2/SHA256SUMS
v0.4.1 play-console-mcp-v0.4.1-macos-universal.tar.gz 38367325f764f8f411655945e980f7f9578562fee56cc91a084489fb7b69000a https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.1/play-console-mcp-v0.4.1-macos-universal.tar.gz
v0.4.1 play-console-mcp-v0.4.1-linux-x86_64.tar.gz 2df482339333361aaf9c2401c63e23021b254dab2802fc68a7cd7df80688bd38 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.1/play-console-mcp-v0.4.1-linux-x86_64.tar.gz
v0.4.1 play-console-mcp-v0.4.1-linux-aarch64.tar.gz 8a654209e4aa856abfed11b2ea75d61f095e23979463036f03af92fc8ae68c75 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.1/play-console-mcp-v0.4.1-linux-aarch64.tar.gz
v0.4.1 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.1/SHA256SUMS
v0.4.0 play-console-mcp-v0.4.0-macos-universal.tar.gz 5b5bbdeda5b7e73a6c7f92c3654cdf59b940e57cfea6f334af0503d1b94427aa https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.0/play-console-mcp-v0.4.0-macos-universal.tar.gz
v0.4.0 play-console-mcp-v0.4.0-linux-x86_64.tar.gz 182655f9fdad64559c044cc5bfed819edbbe6bc6dec03558a519a4fe25e158fe https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.0/play-console-mcp-v0.4.0-linux-x86_64.tar.gz
v0.4.0 play-console-mcp-v0.4.0-linux-aarch64.tar.gz e8f22d077cfe66983bfa5b38905ddc2e1c691a17a0cf2dced63192ed568da0ae https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.0/play-console-mcp-v0.4.0-linux-aarch64.tar.gz
v0.4.0 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.4.0/SHA256SUMS
v0.3.3 play-console-mcp-v0.3.3-macos-universal.tar.gz 8b86c2d5f9dac083cce847fafddc2c25ddd39a9194ad8bbc4f0f3f16e0cd7290 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.3/play-console-mcp-v0.3.3-macos-universal.tar.gz
v0.3.3 play-console-mcp-v0.3.3-linux-x86_64.tar.gz 9901a5e48cae4c14b366efb46bb420af73f619edc3bbf2b23821e27e38304b42 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.3/play-console-mcp-v0.3.3-linux-x86_64.tar.gz
v0.3.3 play-console-mcp-v0.3.3-linux-aarch64.tar.gz dbc9b7ef67f44f671345e74c7f2a3667e7f543935eb0090775e8fd1e82a632b2 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.3/play-console-mcp-v0.3.3-linux-aarch64.tar.gz
v0.3.3 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.3/SHA256SUMS
v0.3.2 play-console-mcp-v0.3.2-macos-universal.tar.gz 3c9fcda84669adaae3abb50ecbfb213b983c90b97c03ea4ab419d5710636be42 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.2/play-console-mcp-v0.3.2-macos-universal.tar.gz
v0.3.2 play-console-mcp-v0.3.2-linux-x86_64.tar.gz 2f16d34331a6934ac7afd979b668b36b64cb96f65892ac622efeb71a1c2ad688 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.2/play-console-mcp-v0.3.2-linux-x86_64.tar.gz
v0.3.2 play-console-mcp-v0.3.2-linux-aarch64.tar.gz 7a94a631f6b9dd593e1b2b569ec69e55f440e367587325af073d897b8e74f93b https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.2/play-console-mcp-v0.3.2-linux-aarch64.tar.gz
v0.3.2 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.2/SHA256SUMS
v0.3.1 play-console-mcp-v0.3.1-macos-universal.tar.gz ae13ab8fb5b8b8ee878acdbdb722178146ebcce93f8391855bb63e6db0cd4c3c https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.1/play-console-mcp-v0.3.1-macos-universal.tar.gz
v0.3.1 play-console-mcp-v0.3.1-linux-x86_64.tar.gz cfcc0814fbcf9266489ca4f86153882ef4a8638f254612cbafa9ea672e6744f2 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.1/play-console-mcp-v0.3.1-linux-x86_64.tar.gz
v0.3.1 play-console-mcp-v0.3.1-linux-aarch64.tar.gz 12afd75a22b234a38a8e9df1687b3e416c15774525a2dc2c6f1141e85c85d62a https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.1/play-console-mcp-v0.3.1-linux-aarch64.tar.gz
v0.3.1 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.3.1/SHA256SUMS
v0.2.0 play-console-mcp-v0.2.0-macos-universal.tar.gz 5759618c13ffaa3738d3988ebc4954808abd75999ca4ecb90ecd3348befa6025 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.2.0/play-console-mcp-v0.2.0-macos-universal.tar.gz
v0.2.0 play-console-mcp-v0.2.0-linux-x86_64.tar.gz b2b335aa39a49893996bf38deb092dd57e78f8a7408992fbb624f4737ba720a3 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.2.0/play-console-mcp-v0.2.0-linux-x86_64.tar.gz
v0.2.0 play-console-mcp-v0.2.0-linux-aarch64.tar.gz 266310dff6f20bb686efc33dd37855145427107ed3d6d59c8f1aba01217a4c5f https://github.com/filipov-dev/play-console-mcp/releases/download/v0.2.0/play-console-mcp-v0.2.0-linux-aarch64.tar.gz
v0.2.0 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.2.0/SHA256SUMS
v0.1.1 play-console-mcp-v0.1.1-macos-universal.tar.gz 44aadcc406a12e15a5aadd6115cdae008f92eab171093801e632debd56d3e5e6 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.1/play-console-mcp-v0.1.1-macos-universal.tar.gz
v0.1.1 play-console-mcp-v0.1.1-linux-x86_64.tar.gz c69a4e4885973214a92ff968cc446e5d3478876f30c5a6666dd9b2404d06c607 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.1/play-console-mcp-v0.1.1-linux-x86_64.tar.gz
v0.1.1 play-console-mcp-v0.1.1-linux-aarch64.tar.gz 376ea60df35201fd802af27faed83644dcc32d415af1abc1964e1ecff561f2f5 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.1/play-console-mcp-v0.1.1-linux-aarch64.tar.gz
v0.1.1 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.1/SHA256SUMS
v0.1.0 play-console-mcp-v0.1.0-macos-universal.tar.gz 0d5de533bd9193ba466d8e33a7cc8c0ca71204717364a949e7c989ef5cd14351 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.0/play-console-mcp-v0.1.0-macos-universal.tar.gz
v0.1.0 play-console-mcp-v0.1.0-linux-x86_64.tar.gz a5e48d6d21aaca850707556834ada375a4244cf85d6e994308fb3ced8f990b4e https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.0/play-console-mcp-v0.1.0-linux-x86_64.tar.gz
v0.1.0 play-console-mcp-v0.1.0-linux-aarch64.tar.gz eb4f8ff358d32bf0392d33e31d0d6d65c1f5b80ed4dc7820d8992e1181f98a82 https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.0/play-console-mcp-v0.1.0-linux-aarch64.tar.gz
v0.1.0 SHA256SUMS - https://github.com/filipov-dev/play-console-mcp/releases/download/v0.1.0/SHA256SUMS
'
# @@RELEASES_END@@

usage() {
  cat <<EOF
Install or update play-console-mcp.

Usage: install.sh [options]

Options:
  --version <vX.Y.Z>  Install this release instead of the latest one.
  --prefix <dir>      Install into <dir>/bin (default: \$HOME/.local).
  --bin-dir <dir>     Install into <dir> exactly (overrides --prefix).
  --force             Reinstall even if this version is already installed.
  --list              List the available releases and exit.
  -h, --help          Show this help.

With curl:
  curl -fsSL $INSTALLER_URL | tar -xzO | sh -s -- --version v0.1.0
EOF
}

say() { printf '%s\n' "$*" >&2; }
err() { say "error: $*"; exit 1; }

# Everything runs inside main(): a partially downloaded script does nothing,
# because sh reads the whole function before calling it.
main() {
  VERSION=""
  PREFIX=""
  BIN_DIR=""
  FORCE=0
  LIST=0
  while [ $# -gt 0 ]; do
    case "$1" in
      --version)
        [ $# -ge 2 ] || err "--version needs a value, for example --version v0.1.0"
        VERSION="$2"; shift 2 ;;
      --version=*) VERSION="${1#*=}"; shift ;;
      --prefix)
        [ $# -ge 2 ] || err "--prefix needs a directory"
        PREFIX="$2"; shift 2 ;;
      --prefix=*) PREFIX="${1#*=}"; shift ;;
      --bin-dir)
        [ $# -ge 2 ] || err "--bin-dir needs a directory"
        BIN_DIR="$2"; shift 2 ;;
      --bin-dir=*) BIN_DIR="${1#*=}"; shift ;;
      --force) FORCE=1; shift ;;
      --list) LIST=1; shift ;;
      -h | --help) usage; exit 0 ;;
      *) usage >&2; err "unknown option: $1" ;;
    esac
  done

  case "$VERSION" in
    "") ;;
    v*) ;;
    *) VERSION="v$VERSION" ;;
  esac
  if [ -n "$VERSION" ] && ! printf '%s' "$VERSION" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$'; then
    err "invalid version '$VERSION' (expected vX.Y.Z)"
  fi

  if [ -z "$BIN_DIR" ]; then
    if [ -n "$PREFIX" ]; then
      BIN_DIR="${PREFIX%/}/bin"
    else
      [ -n "${HOME:-}" ] || err "HOME is not set; pass --prefix or --bin-dir"
      BIN_DIR="$HOME/.local/bin"
    fi
  fi

  # --- Tools -------------------------------------------------------------------
  # Test hooks (used by the project's CI, not needed otherwise):
  # PLAY_CONSOLE_MCP_INSTALL_TEST=1 allows file:// links in the release list,
  # PLAY_CONSOLE_MCP_INSTALL_RELEASES=<file> replaces the release list.
  TEST_MODE="${PLAY_CONSOLE_MCP_INSTALL_TEST:-0}"
  TEST_RELEASES="${PLAY_CONSOLE_MCP_INSTALL_RELEASES:-}"

  if command -v curl >/dev/null 2>&1; then
    DOWNLOADER=curl
  elif command -v wget >/dev/null 2>&1; then
    DOWNLOADER=wget
  else
    err "curl or wget is required"
  fi
  # download <url> <file>: HTTPS only (redirects too, with curl).
  download() {
    case "$1" in
      https://*) ;;
      file://*)
        [ "$TEST_MODE" = 1 ] || return 1
        cp "${1#file://}" "$2"
        return
        ;;
      *) return 1 ;;
    esac
    if [ "$DOWNLOADER" = curl ]; then
      curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 \
        --connect-timeout 20 -o "$2" "$1"
    else
      wget -q -O "$2" "$1"
    fi
  }

  if command -v sha256sum >/dev/null 2>&1; then
    sha256_of() { sha256sum "$1" | cut -d' ' -f1; }
  elif command -v shasum >/dev/null 2>&1; then
    sha256_of() { shasum -a 256 "$1" | cut -d' ' -f1; }
  else
    err "sha256sum or shasum is required"
  fi
  command -v tar >/dev/null 2>&1 || err "tar is required"

  # --- Platform ----------------------------------------------------------------
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Linux)
      case "$arch" in
        x86_64 | amd64) PLATFORM="linux-x86_64" ;;
        aarch64 | arm64) PLATFORM="linux-aarch64" ;;
        *) err "unsupported CPU '$arch' on Linux (x86_64 and aarch64 are supported); build from source: $REPO_URL" ;;
      esac
      ;;
    Darwin)
      # One universal binary for Apple silicon and Intel.
      PLATFORM="macos-universal"
      ;;
    *) err "unsupported OS '$os' (Linux and macOS are supported); build from source: $REPO_URL" ;;
  esac

  WORK="$(mktemp -d 2>/dev/null || mktemp -d -t play-console-mcp)"
  trap 'rm -rf "$WORK"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  # --- Release list --------------------------------------------------------------
  if [ -n "$TEST_RELEASES" ]; then
    cp "$TEST_RELEASES" "$WORK/releases"
  elif [ -n "$RELEASES" ]; then
    printf '%s\n' "$RELEASES" > "$WORK/releases"
  else
    say "Fetching the release list..."
    download "$INSTALLER_URL" "$WORK/installer.tar.gz" \
      || err "cannot download the release list from $INSTALLER_URL"
    tar -xzOf "$WORK/installer.tar.gz" > "$WORK/installer.sh" \
      || err "cannot unpack the release list"
    sed -n '/^# @@RELEASES_BEGIN@@$/,/^# @@RELEASES_END@@$/p' "$WORK/installer.sh" > "$WORK/releases"
  fi
  # Only well-formed lines: tag, asset name, checksum, URL.
  grep -E '^v[0-9][^ ]* [^ ]+ ([0-9a-f]{64}|-) [^ ]+$' "$WORK/releases" > "$WORK/releases.ok" || true
  [ -s "$WORK/releases.ok" ] || err "the release list is empty; see $REPO_URL/releases"

  if [ "$LIST" -eq 1 ]; then
    cut -d' ' -f1 "$WORK/releases.ok" | uniq
    exit 0
  fi

  if [ -z "$VERSION" ]; then
    # The list is ordered newest first.
    VERSION="$(head -n1 "$WORK/releases.ok" | cut -d' ' -f1)"
  fi
  ARCHIVE="$BIN_NAME-$VERSION-$PLATFORM.tar.gz"

  # lookup <asset name> -> "<sha256> <url>"
  lookup() {
    awk -v t="$VERSION" -v n="$1" '$1 == t && $2 == n { print $3, $4; exit }' "$WORK/releases.ok"
  }
  archive_entry="$(lookup "$ARCHIVE")"
  if [ -z "$archive_entry" ]; then
    if ! cut -d' ' -f1 "$WORK/releases.ok" | grep -qx "$VERSION"; then
      err "release $VERSION is not available for installation. Available: $(cut -d' ' -f1 "$WORK/releases.ok" | uniq | tr '\n' ' ')"
    fi
    err "release $VERSION has no archive for $PLATFORM"
  fi
  archive_sha="${archive_entry%% *}"
  archive_url="${archive_entry#* }"
  sums_entry="$(lookup SHA256SUMS)"
  [ -n "$sums_entry" ] || err "release $VERSION has no SHA256SUMS"
  sums_url="${sums_entry#* }"

  # --- Already installed? ----------------------------------------------------------
  target="$BIN_DIR/$BIN_NAME"
  if [ "$FORCE" -eq 0 ] && [ -x "$target" ]; then
    current="$("$target" --version </dev/null 2>/dev/null | awk '{ print $2 }' || true)"
    if [ "v$current" = "$VERSION" ]; then
      say "$BIN_NAME $VERSION is already installed in $BIN_DIR (use --force to reinstall)."
      exit 0
    fi
  fi

  # --- Download and verify ---------------------------------------------------------
  say "Downloading $ARCHIVE..."
  download "$archive_url" "$WORK/$ARCHIVE" || err "download failed: $archive_url"
  download "$sums_url" "$WORK/SHA256SUMS" || err "download failed: $sums_url"

  expected="$(awk -v n="$ARCHIVE" '{ f = $2; sub(/^\*/, "", f) } f == n { print $1; exit }' "$WORK/SHA256SUMS")"
  [ -n "$expected" ] || err "SHA256SUMS of $VERSION has no entry for $ARCHIVE"
  actual="$(sha256_of "$WORK/$ARCHIVE")"
  if [ "$actual" != "$expected" ]; then
    err "checksum mismatch for $ARCHIVE: got $actual, SHA256SUMS has $expected"
  fi
  if [ "$archive_sha" != "-" ] && [ "$archive_sha" != "$expected" ]; then
    err "checksum of $ARCHIVE in SHA256SUMS does not match the release list"
  fi
  say "Checksum OK (sha256 $actual)."

  # --- Install ---------------------------------------------------------------------
  mkdir "$WORK/unpacked"
  tar -xzf "$WORK/$ARCHIVE" -C "$WORK/unpacked" || err "cannot unpack $ARCHIVE"
  binary="$WORK/unpacked/$BIN_NAME-$VERSION-$PLATFORM/$BIN_NAME"
  [ -f "$binary" ] || err "$ARCHIVE does not contain $BIN_NAME"
  chmod 0755 "$binary"
  "$binary" --version </dev/null >/dev/null 2>&1 || err "the downloaded binary does not run on this system ($os $arch)"

  mkdir -p "$BIN_DIR" || err "cannot create $BIN_DIR"
  # Copy next to the target and rename: the swap is atomic, and a running
  # server keeps its old binary.
  tmp_target="$BIN_DIR/.$BIN_NAME.tmp.$$"
  cp "$binary" "$tmp_target" || err "cannot write to $BIN_DIR (pass --prefix or --bin-dir)"
  chmod 0755 "$tmp_target"
  mv -f "$tmp_target" "$target" || { rm -f "$tmp_target"; err "cannot replace $target"; }

  say "Installed $("$target" --version </dev/null) to $target"

  # --- PATH ----------------------------------------------------------------------
  case ":${PATH:-}:" in
    *":$BIN_DIR:"* | *":${BIN_DIR%/}:"*)
      found="$(command -v "$BIN_NAME" 2>/dev/null || true)"
      if [ -n "$found" ] && [ "$found" != "$target" ]; then
        say "warning: '$BIN_NAME' in PATH resolves to $found, not $target."
      fi
      ;;
    *)
      say ""
      say "warning: $BIN_DIR is not in PATH. Add it and open a new terminal:"
      case "${SHELL:-}" in
        */zsh) say "  echo 'export PATH=\"$BIN_DIR:\$PATH\"' >> ~/.zshrc" ;;
        */bash)
          if [ "$os" = Darwin ]; then
            say "  echo 'export PATH=\"$BIN_DIR:\$PATH\"' >> ~/.bash_profile"
          else
            say "  echo 'export PATH=\"$BIN_DIR:\$PATH\"' >> ~/.bashrc"
          fi
          ;;
        */fish) say "  fish_add_path '$BIN_DIR'" ;;
        *) say "  echo 'export PATH=\"$BIN_DIR:\$PATH\"' >> ~/.profile" ;;
      esac
      ;;
  esac

  say ""
  say "Next: register the server in an MCP client, for example:"
  say "  $BIN_NAME connect claude-code"
}

main "$@"
