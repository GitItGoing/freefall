#!/bin/sh
# Install Freefall, the open-source voice and screen agent, in one line:
#
#   curl -fsSL https://walidboulanouar.github.io/freefall/install.sh | sh
#
# macOS 14+: downloads Freefall-macOS.dmg from the latest release of
# https://github.com/walidboulanouar/freefall, checks it against SHA256SUMS from the same release, copies
# Freefall.app to /Applications (or ~/Applications when /Applications is not
# writable), clears the download quarantine flag on that app only, and opens it.
# Linux (x86_64 and aarch64): puts the AppImage for this machine in
# ~/.local/bin/freefall after the same check, and a hidden desktop entry,
# ai.freefall.app.desktop, in ~/.local/share/applications: GNOME binds the stop
# shortcut only for an app that has one. A file of that name that this script
# did not write is left alone.
# Windows: prints the MSI link.
#
# A checksum that is missing or does not match stops the script before
# anything is mounted or installed. It never uses sudo.
#
# Optional settings (environment):
#   FREEFALL_INSTALL_DIR   where Freefall.app (macOS) or freefall (Linux) goes
#   FREEFALL_NO_OPEN=1     do not open the app when done
#   FREEFALL_REPO=owner/name   use the latest release of this GitHub repo (a fork)
#   FREEFALL_NO_DESKTOP_ENTRY=1   Linux: no desktop entry; removes the one an
#                          earlier run wrote
#   FREEFALL_RELEASE_URL   fetch release files from here instead (mirrors, tests)
#   FREEFALL_OS, FREEFALL_ARCH   override uname (tests)
set -eu

REPO='walidboulanouar/freefall'
DMG_NAME=Freefall-macOS.dmg
APPIMAGE_X86_64=Freefall-linux-x86_64.AppImage
APPIMAGE_AARCH64=Freefall-linux-aarch64.AppImage
MSI_NAME=Freefall-windows-x64.msi
SUMS_NAME=SHA256SUMS
# The app id the Linux client gives the desktop portal (clients/linux/src/monitor.rs).
APP_ID=ai.freefall.app
# The line that marks a desktop entry as this script's own.
ENTRY_MARK='X-Freefall-Installed-By=install.sh'

TMP=""
MNT=""
STAGE=""
ENTRY_STAGE=""

say() { printf '%s\n' "$*"; }
fail() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [ -n "$MNT" ]; then
    hdiutil detach -quiet "$MNT" >/dev/null 2>&1 || hdiutil detach -force -quiet "$MNT" >/dev/null 2>&1 || true
  fi
  if [ -n "$STAGE" ]; then rm -rf "$STAGE"; fi
  if [ -n "$ENTRY_STAGE" ]; then rm -f "$ENTRY_STAGE"; fi
  if [ -n "$TMP" ]; then rm -rf "$TMP"; fi
}

# valid_repo <text>: exactly owner/name, in the characters GitHub allows.
valid_repo() (
  LC_ALL=C
  export LC_ALL
  owner=${1%%/*}
  name=${1#*/}
  case "$1" in */*) ;; *) exit 1 ;; esac
  case "$owner" in '' | -* | *[!A-Za-z0-9_-]*) exit 1 ;; esac
  case "$name" in '' | . | .. | *[!A-Za-z0-9._-]*) exit 1 ;; esac
  [ "${#owner}" -le 39 ] && [ "${#name}" -le 100 ]
)

release_base() {
  if [ -n "${FREEFALL_REPO:-}" ]; then
    valid_repo "$FREEFALL_REPO" || fail "FREEFALL_REPO must be a GitHub repo as owner/name; nothing was installed"
    REPO=$FREEFALL_REPO
  fi
  if [ -n "${FREEFALL_RELEASE_URL:-}" ]; then
    BASE=${FREEFALL_RELEASE_URL%/}
    return
  fi
  case "$REPO" in
    *'{{'*) fail "this is the unrendered template of the installer; use the one-liner from the README" ;;
  esac
  BASE="https://github.com/$REPO/releases/latest/download"
  if [ -n "${FREEFALL_REPO:-}" ]; then say "Using the releases of $REPO (FREEFALL_REPO)"; fi
}

# fetch <url> <file>: HTTPS only (file:// for a local mirror), redirects HTTPS only.
fetch() {
  curl -fsSL --proto '=https,file' --proto-redir '=https' --retry 2 -o "$2" "$1" \
    || fail "could not download $1 (is there a release with this file yet?)"
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "none"
  fi
}

# listed_sum <name>: its SHA-256 in SHA256SUMS, or nothing.
listed_sum() {
  awk -v n="$1" '{ f = $2; sub(/^\*/, "", f); if (f == n) { print tolower($1); exit } }' "$TMP/$SUMS_NAME"
}

# verify <file> <name>: the file's SHA-256 must equal the line for <name> in SHA256SUMS.
verify() {
  expected=$(listed_sum "$2")
  [ -n "$expected" ] || fail "$2 is not listed in $SUMS_NAME; nothing was installed"
  case "$expected" in
    *[!0-9a-f]*) fail "$SUMS_NAME has a malformed line for $2; nothing was installed" ;;
  esac
  [ "${#expected}" -eq 64 ] || fail "$SUMS_NAME has a malformed line for $2; nothing was installed"
  actual=$(sha256_of "$1")
  [ "$actual" != "none" ] || fail "need sha256sum or shasum to check the download; nothing was installed"
  [ "$actual" = "$expected" ] || fail "checksum mismatch for $2 (expected $expected, got $actual); nothing was installed"
  say "Checksum OK ($2)"
}

download_checked() {
  TMP=$(mktemp -d "${TMPDIR:-/tmp}/freefall-install.XXXXXX")
  say "Downloading $1"
  fetch "$BASE/$SUMS_NAME" "$TMP/$SUMS_NAME"
  [ -n "$(listed_sum "$1")" ] \
    || fail "this release has no $1 (it is not listed in $SUMS_NAME); nothing was installed"
  fetch "$BASE/$1" "$TMP/$1"
  verify "$TMP/$1" "$1"
}

install_macos() {
  ver=$(sw_vers -productVersion 2>/dev/null || echo 0)
  major=${ver%%.*}
  [ "$major" -ge 14 ] 2>/dev/null || fail "Freefall needs macOS 14 or newer (this Mac has $ver)."
  command -v hdiutil >/dev/null 2>&1 || fail "hdiutil not found"

  if [ -n "${FREEFALL_INSTALL_DIR:-}" ]; then
    DEST=$FREEFALL_INSTALL_DIR
  elif [ -w /Applications ]; then
    DEST=/Applications
  else
    DEST="$HOME/Applications"
    say "/Applications is not writable for this user, installing to $DEST"
  fi

  download_checked "$DMG_NAME"

  MNT="$TMP/mnt"
  mkdir "$MNT"
  hdiutil attach -nobrowse -readonly -noautoopen -quiet -mountpoint "$MNT" "$TMP/$DMG_NAME" \
    || fail "could not open $DMG_NAME"
  [ -d "$MNT/Freefall.app" ] || fail "Freefall.app is not in $DMG_NAME"

  mkdir -p "$DEST" || fail "cannot create $DEST"
  [ -w "$DEST" ] || fail "cannot write to $DEST"
  STAGE="$DEST/.Freefall.app.installing"
  rm -rf "$STAGE"
  ditto "$MNT/Freefall.app" "$STAGE" || fail "could not copy Freefall.app to $DEST"
  hdiutil detach -quiet "$MNT" >/dev/null 2>&1 || hdiutil detach -force -quiet "$MNT" >/dev/null 2>&1 || true
  MNT=""

  if [ -e "$DEST/Freefall.app" ]; then
    rm -rf "$DEST/Freefall.app" || fail "could not replace $DEST/Freefall.app"
  fi
  mv "$STAGE" "$DEST/Freefall.app" || fail "could not move Freefall.app into $DEST"
  STAGE=""
  # Only this app, and only after its checksum matched.
  xattr -dr com.apple.quarantine "$DEST/Freefall.app" 2>/dev/null || true
  say "Installed $DEST/Freefall.app"

  if pgrep -x Freefall >/dev/null 2>&1; then
    say "Freefall is running: quit it from the menu bar and open it again to use this version."
  fi
  if [ "${FREEFALL_NO_OPEN:-0}" != 1 ]; then
    open "$DEST/Freefall.app" || say "Open it from $DEST."
  fi
}

# desktop_exec <absolute path>: the path as the program in a desktop entry's
# Exec line. In double quotes, with \ " $ ` escaped, then every backslash
# doubled, which is how a desktop file writes one.
desktop_exec() {
  printf '"%s"' "$(printf '%s' "$1" | sed -e 's/[\\"$`]/\\&/g' -e 's/\\/\\\\/g')"
}

# our_entry <file>: a desktop entry this script wrote (never a link).
our_entry() {
  [ -f "$1" ] && [ ! -L "$1" ] && grep -qxF "$ENTRY_MARK" "$1" 2>/dev/null
}

# desktop_entry <absolute path of freefall>: write, or with
# FREEFALL_NO_DESKTOP_ENTRY=1 remove, the entry GNOME needs. Freefall itself is
# installed by now, so a problem here is said and does not fail the install.
desktop_entry() {
  data=${XDG_DATA_HOME:-}
  case "$data" in /*) ;; *) data="${HOME:-}/.local/share" ;; esac # a relative path is invalid (XDG)
  [ "$data" != /.local/share ] || return 0 # no home folder: a service, not a desktop
  entry="$data/applications/$APP_ID.desktop"

  if { [ -e "$entry" ] || [ -L "$entry" ]; } && ! our_entry "$entry"; then
    say "Left $entry as it is: this installer did not write it."
    return 0
  fi
  if [ "${FREEFALL_NO_DESKTOP_ENTRY:-0}" = 1 ]; then
    [ -e "$entry" ] || return 0
    if rm -f "$entry"; then say "Removed $entry"; else say "warning: could not remove $entry" >&2; fi
    return 0
  fi
  case "$1" in
    *[[:cntrl:]]* | *=* | *%*)
      say "warning: no desktop entry: its Exec line cannot hold the path $1. GNOME will not bind the stop shortcut." >&2
      return 0
      ;;
  esac

  ENTRY_STAGE=""
  if mkdir -p "$data/applications" \
    && ENTRY_STAGE=$(mktemp "$data/applications/.$APP_ID.XXXXXX") \
    && cat >"$ENTRY_STAGE" <<EOF && chmod 644 "$ENTRY_STAGE" && mv -f "$ENTRY_STAGE" "$entry"; then
# Written by Freefall's install.sh, which replaces it on the next install.
# To keep your own changes, delete the $ENTRY_MARK line.
[Desktop Entry]
Type=Application
Name=Freefall
Comment=Open-source voice and screen agent
Exec=$(desktop_exec "$1")
Terminal=true
NoDisplay=true
$ENTRY_MARK
EOF
    ENTRY_STAGE=""
    say "Installed $entry (GNOME needs it for the stop shortcut)"
  else
    say "warning: could not write $entry. GNOME will not bind the stop shortcut." >&2
  fi
}

# The client is built on Ubuntu 24.04 and does not start with an older glibc
# (the loader stops it), nor on a system with another C library. When getconf
# says nothing about it, the install goes on.
check_glibc() {
  libc=$(getconf GNU_LIBC_VERSION 2>/dev/null) || return 0
  version=${libc#glibc }
  case "$version" in *.*) ;; *) return 0 ;; esac
  major=${version%%.*}
  minor=${version#*.}
  minor=${minor%%[!0-9]*}
  case "$major$minor" in '' | *[!0-9]*) return 0 ;; esac
  if [ -z "$major" ] || [ -z "$minor" ]; then return 0; fi
  if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 39 ]; }; then
    fail "the Linux builds need glibc 2.39 or newer (Ubuntu 24.04, Debian 13, Fedora 40); this system has $version"
  fi
}

install_linux() {
  arch=${FREEFALL_ARCH:-$(uname -m)}
  case "$arch" in
    x86_64 | amd64) appimage=$APPIMAGE_X86_64 ;;
    aarch64 | arm64) appimage=$APPIMAGE_AARCH64 ;;
    *) fail "the Linux builds are for x86_64 and aarch64 (ARM64); this machine is $arch" ;;
  esac
  # uname names the kernel: a 32-bit system on a 64-bit one cannot run either build.
  if [ "$(getconf LONG_BIT 2>/dev/null || true)" = 32 ]; then
    fail "the Linux builds need a 64-bit system; this one is 32-bit on a 64-bit kernel ($arch)"
  fi
  check_glibc
  DEST=${FREEFALL_INSTALL_DIR:-"$HOME/.local/bin"}
  case "$DEST" in /*) ;; *) DEST="$PWD/$DEST" ;; esac
  [ ! -d "$DEST/freefall" ] || fail "$DEST/freefall is a folder; nothing was installed"

  download_checked "$appimage"

  mkdir -p "$DEST" || fail "cannot create $DEST"
  # Copied next to its final name first, then renamed: the old freefall stays
  # whole until the new one replaces it, also when this is cut short. A copy a
  # power cut left behind goes after a day.
  find "$DEST" -maxdepth 1 -type f -name '.freefall.installing.*' -mtime +0 -exec rm -f {} + 2>/dev/null || true
  STAGE=$(mktemp "$DEST/.freefall.installing.XXXXXX") || fail "cannot write to $DEST"
  if ! { cp "$TMP/$appimage" "$STAGE" && chmod 755 "$STAGE" && mv -f "$STAGE" "$DEST/freefall"; }; then
    fail "could not write $DEST/freefall"
  fi
  STAGE=""
  say "Installed $DEST/freefall"
  desktop_entry "$DEST/freefall"
  case ":$PATH:" in
    *":$DEST:"*) say "Run: freefall" ;;
    *) say "Run: $DEST/freefall (or add $DEST to your PATH)" ;;
  esac
}

main() {
  trap cleanup EXIT
  trap 'exit 130' INT TERM
  command -v curl >/dev/null 2>&1 || fail "curl not found"
  release_base
  os=${FREEFALL_OS:-$(uname -s)}
  case "$os" in
    Darwin | darwin) install_macos ;;
    Linux | linux) install_linux ;;
    MINGW* | MSYS* | CYGWIN* | Windows* | windows)
      say "On Windows, download and run the installer:"
      say "  $BASE/$MSI_NAME"
      say "Check it against $BASE/$SUMS_NAME"
      ;;
    *) fail "no Freefall build for $os" ;;
  esac
}

# Everything runs from here, so a download cut short by the network runs nothing.
main "$@"
