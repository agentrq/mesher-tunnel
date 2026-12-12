#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
#
# mesher-tunnel installer and updater.
#
#   curl -fsSL https://raw.githubusercontent.com/agentrq/mesher-tunnel/main/setup/install.sh | sh
#
# It downloads the release archive for this machine from GitHub Releases,
# verifies it against the release's checksums.txt, and puts `mesher-tunnel`
# in ~/.local/bin. Running it again updates in place.
#
# It installs and nothing else: it does not enrol the machine and does not
# start anything. Enrolling decides which mesher account may run programs
# here, which is a decision to make with a code in front of you.
#
# The checksum is mandatory, and there is no flag to skip it: this binary
# runs programs on this machine for a server, so a download this script
# cannot vouch for must never reach the disk.
#
# It refuses root, as mesher-tunnel does: a connector should be able to do
# what you can and no more. It never uses sudo.
#
# Constraints worth knowing before editing:
#
#   * POSIX sh only: piped into `sh` it runs under dash on most Linux.
#   * Nothing may read stdin: with `curl ... | sh` the script *is* stdin.
#   * ASCII only: macOS /bin/sh is bash 3.2, which under `set -u` folds a
#     UTF-8 byte after a variable name into the name.
#
# Environment:
#
#   MESHER_TUNNEL_VERSION       a release to install, e.g. 0.1.0 or v0.1.0
#                               (default: the latest)
#   MESHER_TUNNEL_INSTALL_DIR   where to put it (default: ~/.local/bin)
#   GITHUB_TOKEN                used for the API call, if set

set -eu

REPO="agentrq/mesher-tunnel"
API="https://api.github.com/repos/$REPO/releases"
DOWNLOADS="https://github.com/$REPO/releases/download"
RELEASES_PAGE="https://github.com/$REPO/releases"
SERVER="https://app.mesher.sh"

VERSION="${MESHER_TUNNEL_VERSION:-}"
INSTALL_DIR="${MESHER_TUNNEL_INSTALL_DIR:-}"

TMPDIR_=""

say() { printf '%s\n' "$*"; }
note() { printf '  %s\n' "$*"; }
die() {
	printf 'error: %s\n' "$*" >&2
	exit 1
}

cleanup() {
	[ -n "$TMPDIR_" ] && [ -d "$TMPDIR_" ] && rm -rf "$TMPDIR_"
	return 0
}
trap cleanup EXIT INT TERM

case "${1:-}" in
-h | --help)
	say "mesher-tunnel installer. Environment: MESHER_TUNNEL_VERSION, MESHER_TUNNEL_INSTALL_DIR, GITHUB_TOKEN"
	exit 0
	;;
"") ;;
*) die "unknown option: $1 (settings are environment variables; see --help)" ;;
esac

if [ "$(id -u)" = "0" ]; then
	die "do not run this as root. mesher-tunnel refuses to run as root, so a connector can only do what you can. Run it as the user that will run mesher-tunnel."
fi

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v tar >/dev/null 2>&1 || die "tar is required"

# ---------------------------------------------------------------- the machine

case "$(uname -s)" in
Linux) os="linux" ;;
Darwin) os="macos" ;;
*) die "unsupported system: $(uname -s). On Windows use install.ps1; downloads are at $RELEASES_PAGE" ;;
esac

case "$(uname -m)" in
x86_64 | amd64) arch="x86_64" ;;
arm64 | aarch64) arch="aarch64" ;;
*) die "unsupported architecture: $(uname -m). See $RELEASES_PAGE" ;;
esac

filename="mesher-tunnel-${os}-${arch}.tar.gz"

# --------------------------------------------------------------- the release

if [ -n "$VERSION" ]; then
	tag="v${VERSION#v}"
else
	say "Looking up the latest mesher-tunnel release..."
	if [ -n "${GITHUB_TOKEN:-}" ]; then
		latest="$(curl -fsSL -H 'Accept: application/vnd.github+json' \
			-H "Authorization: Bearer $GITHUB_TOKEN" "$API/latest" </dev/null)" ||
			die "could not reach the GitHub release API. Is the network up?"
	else
		latest="$(curl -fsSL -H 'Accept: application/vnd.github+json' "$API/latest" </dev/null)" ||
			die "could not reach the GitHub release API. Is the network up?"
	fi
	# grep rather than a JSON parser: jq may not be installed.
	tag="$(printf '%s' "$latest" | grep -o '"tag_name": *"[^"]*"' |
		sed 's/^[^:]*: *"//; s/"$//' | head -n 1 || true)"
	[ -n "$tag" ] || die "no mesher-tunnel release found. See $RELEASES_PAGE"
fi
version="${tag#v}"

# ------------------------------------------------------- where it is going

dest_dir="$INSTALL_DIR"
if [ -z "$dest_dir" ]; then
	dest_dir="$HOME/.local/bin"
fi
dest="$dest_dir/mesher-tunnel"

if [ -x "$dest" ]; then
	current="$("$dest" version 2>/dev/null | head -n 1 || true)"
	if [ "$current" = "mesher-tunnel $version" ]; then
		say "mesher-tunnel $version is already installed at $dest."
		say "Next, if this machine is not enrolled yet:"
		say "  mesher-tunnel enroll --server $SERVER"
		exit 0
	fi
fi

# ------------------------------------------------------------- the download

TMPDIR_="$(mktemp -d "${TMPDIR:-/tmp}/mesher-tunnel.XXXXXX")"
download="$TMPDIR_/$filename"

say "Downloading $filename ($tag)..."
if [ -t 2 ]; then
	progress='--progress-bar'
else
	progress='-sS'
fi
curl -fL "$progress" -o "$download" "$DOWNLOADS/$tag/$filename" </dev/null ||
	die "download failed: $DOWNLOADS/$tag/$filename. Is $tag a release? See $RELEASES_PAGE"

checksums="$(curl -fsSL "$DOWNLOADS/$tag/checksums.txt" </dev/null || true)"
[ -n "$checksums" ] || die "could not download checksums.txt for $tag, so $filename cannot be verified. Nothing was installed."

expected="$(printf '%s\n' "$checksums" | awk -v want="$filename" '
	{ name = $2; sub(/^\*/, "", name) }
	name == want { print $1; exit }
')"
[ -n "$expected" ] || die "checksums.txt for $tag does not list $filename. Nothing was installed."

if command -v sha256sum >/dev/null 2>&1; then
	actual="$(sha256sum "$download" | cut -d' ' -f1)"
elif command -v shasum >/dev/null 2>&1; then
	actual="$(shasum -a 256 "$download" | cut -d' ' -f1)"
else
	die "no sha256 tool found (sha256sum or shasum). Cannot verify $filename, so nothing was installed."
fi

if [ "$actual" != "$expected" ]; then
	die "checksum mismatch for $filename: the download is corrupt or has been tampered with. Nothing was installed."
fi
note "Checksum verified."

# ---------------------------------------------------------------- install

tar xzf "$download" -C "$TMPDIR_" || die "could not unpack $filename"
[ -f "$TMPDIR_/mesher-tunnel" ] || die "$filename did not contain a mesher-tunnel binary"

mkdir -p "$dest_dir" 2>/dev/null || true
[ -w "$dest_dir" ] ||
	die "$dest_dir is not writable by you. Pick a folder you own with MESHER_TUNNEL_INSTALL_DIR"
say "Installing to $dest..."
# Through a temporary name, so a running serve keeps its old binary.
cp "$TMPDIR_/mesher-tunnel" "$dest.new" && chmod 0755 "$dest.new" && mv -f "$dest.new" "$dest" ||
	die "could not install into $dest_dir"

say ""
say "Installed mesher-tunnel $version to $dest"

# ------------------------------------------------------------------- PATH

case "$dest_dir" in
"$HOME"/*) shown_dir="\$HOME/${dest_dir#"$HOME"/}" ;;
*) shown_dir="$dest_dir" ;;
esac
rc_file() {
	case "$1" in
	zsh)
		if [ -n "${ZDOTDIR:-}" ]; then
			printf '%s' '"$ZDOTDIR/.zshrc"'
		else
			printf '%s' '~/.zshrc'
		fi
		;;
	bash)
		# A macOS login bash reads only the first of these that exists.
		if [ "$os" = "macos" ]; then
			for rc in .bash_profile .bash_login .profile; do
				if [ -f "$HOME/$rc" ]; then
					printf '~/%s' "$rc"
					return
				fi
			done
			printf '%s' '~/.bash_profile'
		else
			printf '%s' '~/.bashrc'
		fi
		;;
	*) printf '%s' '~/.profile' ;;
	esac
}
path_line() {
	case "$1" in
	fish) printf '%s' "fish -c 'fish_add_path \"$shown_dir\"'" ;;
	*) printf '%s' "echo 'export PATH=\"$shown_dir:\$PATH\"' >> $(rc_file "$1")" ;;
	esac
}
case ":${PATH}:" in
*":$dest_dir:"*)
	found="$(command -v mesher-tunnel 2>/dev/null || true)"
	if [ -n "$found" ] && [ "$found" != "$dest" ]; then
		say ""
		note "Another mesher-tunnel comes first on your PATH: $found"
		note "Remove it, or 'mesher-tunnel' will keep running that one."
	fi
	;;
*)
	user_shell="${SHELL:-sh}"
	user_shell="${user_shell##*/}"
	say ""
	note "$dest_dir is not on your PATH yet. Add it by running this once:"
	note ""
	note "  $(path_line "$user_shell")"
	note ""
	note "then open a new terminal (until then: $dest). Using a different shell?"
	for other in zsh bash fish sh; do
		[ "$other" = "$user_shell" ] && continue
		note "  $(printf '%-5s' "$other:") $(path_line "$other")"
	done
	;;
esac

say ""
say "Next: enrol this machine with mesher (you approve it in your browser):"
say ""
say "  mesher-tunnel enroll --server $SERVER"
