#!/usr/bin/env bash
# hauler one-line installer.
#
#   curl -fsSL https://raw.githubusercontent.com/rmbg58/hauler/main/scripts/install.sh | bash
#
# Downloads the prebuilt binary for this machine from the latest GitHub Release,
# verifies its SHA-256, puts it on PATH, then asks whether to run `hauler install`
# so every AI agent on the machine can call it. Re-running upgrades in place.
#
# Environment overrides:
#   HAULER_VARIANT=full       full build: adds the GUI (`hauler gui`) and magnet links
#   HAULER_VERSION=v0.2.0     pin a release (default: latest)
#   HAULER_BIN_DIR=...        where the binary lands (default: ~/.local/bin)
#   HAULER_DOWNLOAD_DIR=...   where agents save downloads (default: ~/Downloads/hauler)
#   HAULER_NO_INSTALL=1       download only, never register agents (no prompt)
#   HAULER_INSTALL=1          register agents without prompting (for automation)
set -euo pipefail

REPO="rmbg58/hauler"
VERSION="${HAULER_VERSION:-latest}"
BIN_DIR="${HAULER_BIN_DIR:-$HOME/.local/bin}"
VARIANT="${HAULER_VARIANT:-agent}"

case "$VARIANT" in
  agent|default) SUFFIX="" ;;
  full) SUFFIX="-full" ;;
  *) printf 'hauler: HAULER_VARIANT must be "agent" or "full", got "%s"\n' "$VARIANT" >&2; exit 1 ;;
esac

die() { printf 'hauler: %s\n' "$*" >&2; exit 1; }
note() { printf '  %s\n' "$*"; }

need() { command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"; }
need uname
need mkdir

# --- figure out which asset this machine needs -----------------------------
os=$(uname -s)
arch=$(uname -m)

case "$os" in
  Darwin)
    case "$arch" in
      arm64|aarch64) asset="hauler-macos-arm64$SUFFIX" ;;
      x86_64)        asset="hauler-macos-x86_64$SUFFIX" ;;
      *) die "unsupported macOS architecture: $arch (build from source: cargo build --release)" ;;
    esac
    ;;
  Linux)
    case "$arch" in
      x86_64|amd64) asset="hauler-linux-x86_64$SUFFIX" ;;
      *) die "no prebuilt binary for Linux/$arch - build from source: cargo build --release" ;;
    esac
    # The gnu build is the default; musl is only better on a glibc-old distro,
    # and we cannot detect that reliably, so we do not guess.
    ;;
  *)
    die "this script supports macOS and Linux; on Windows use scripts/install.ps1"
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  base="https://github.com/$REPO/releases/latest/download"
else
  base="https://github.com/$REPO/releases/download/$VERSION"
fi

# --- download + verify ------------------------------------------------------
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -qO "$2" "$1"; }
else
  die "need curl or wget"
fi

printf 'hauler installer\n\n'
note "platform  $os/$arch"
note "asset     $asset ($VERSION)"
note "variant   $VARIANT"

fetch "$base/$asset" "$tmp/$asset" || die "download failed: $base/$asset
If this is the first release, the tag may not have finished building yet."

# Proof, not trust: a truncated download would otherwise install a broken binary.
if fetch "$base/$asset.sha256" "$tmp/$asset.sha256" 2>/dev/null; then
  expected=$(cut -d' ' -f1 < "$tmp/$asset.sha256")
  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
  else
    actual=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)
  fi
  [ "$expected" = "$actual" ] || die "checksum mismatch for $asset
  expected $expected
  got      $actual"
  note "checksum  ok"
else
  note "checksum  unavailable (skipped)"
fi

# --- install ---------------------------------------------------------------
mkdir -p "$BIN_DIR"
install -m 0755 "$tmp/$asset" "$BIN_DIR/hauler" 2>/dev/null \
  || { cp "$tmp/$asset" "$BIN_DIR/hauler" && chmod 0755 "$BIN_DIR/hauler"; }
note "installed $BIN_DIR/hauler"

case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *)
    printf '\n%s is not on PATH. Add this to your shell profile:\n' "$BIN_DIR"
    printf '  export PATH="%s:$PATH"\n' "$BIN_DIR"
    ;;
esac

# --- agent registration: ask, unless told not to ---------------------------
# `curl ... | bash` consumes stdin for the script itself, so the prompt must
# read from /dev/tty. Guard with stderr-is-a-tty: in CI / background jobs a
# /dev/tty handle may open yet never deliver input, which would hang `read`.
# With no real terminal, keep the historical behaviour and register - the
# default answer is "yes".
register=1
if [ "${HAULER_NO_INSTALL:-0}" = "1" ]; then
  register=0
elif [ "${HAULER_INSTALL:-0}" = "1" ]; then
  register=1
elif [ -t 2 ] && exec 3</dev/tty 2>/dev/null; then
  printf '\nRegister hauler with the AI agents on this machine?\n'
  printf '  Writes an MCP entry and a SKILL.md only for agents already installed.\n'
  printf '  Other settings are left untouched; a .bak is kept before each write.\n'
  printf '\nRegister now? [Y/n] '
  answer=""
  # A 30 s timeout covers pty-attached jobs with no human (build agents):
  # no answer falls through to the default "yes" instead of hanging.
  IFS= read -r -t 30 answer <&3 || answer=""
  exec 3<&-
  case "$answer" in
    n|N|no|NO|No) register=0 ;;
  esac
fi

if [ "$register" = "0" ]; then
  printf '\nSkipped agent registration. Run "hauler install" whenever you want it.\n'
  exit 0
fi

printf '\n'
if [ -n "${HAULER_DOWNLOAD_DIR:-}" ]; then
  "$BIN_DIR/hauler" install --download-dir "$HAULER_DOWNLOAD_DIR" --no-copy
else
  "$BIN_DIR/hauler" install --no-copy
fi

printf '\nDone. Try it:\n  %s submit "https://example.com/big.iso" --output ~/Downloads/big.iso --start\n' "$BIN_DIR/hauler"
