#!/bin/sh
# Produce an unsigned, local portable tarball, not a release or install package.
set -eu
umask 022
[ "$(uname -s)" = Linux ] || { printf 'Linux build required\n' >&2; exit 64; }
[ "$#" -eq 1 ] || { printf 'Usage: %s ABSOLUTE_DESTINATION.tar.gz\n' "$0" >&2; exit 64; }
case $1 in /*.tar.gz) ;; *) printf 'Use an absolute .tar.gz path\n' >&2; exit 64;; esac
dest=$1
[ ! -e "$dest" ] || { printf 'Destination already exists\n' >&2; exit 73; }
cd "$(dirname "$0")/.."
[ -z "$(git status --porcelain --untracked-files=all)" ] || {
    printf 'Packaging requires a clean checkout\n' >&2; exit 65;
}
rev=$(git rev-parse --verify HEAD)
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked --workspace --release
[ "$rev" = "$(git rev-parse --verify HEAD)" ] &&
[ -z "$(git status --porcelain --untracked-files=all)" ] || {
    printf 'Checkout changed during package build\n' >&2; exit 65;
}
stage=$(mktemp -d)
archive=$(mktemp "${dest}.XXXXXX")
trap 'rm -rf -- "$stage"; rm -f -- "$archive"' EXIT HUP INT TERM
root="$stage/forma-ide"
mkdir -p "$root/bin"
install -m 755 target/release/forma-ide target/release/forma-db target/release/forma-http target/release/forma-review target/release/forma-ext target/release/forma-lang target/release/forma-ask target/release/forma-search "$root/bin/"
install -m 644 LICENSE NOTICE "$root/"
printf '%s\n' "$rev" > "$root/SOURCE_COMMIT"
{
    uname -sm
    getconf GNU_LIBC_VERSION || :
    libs=$(ldd target/release/forma-ide)
    if printf '%s\n' "$libs" | grep -q '=> not found'; then
        printf 'Unresolved runtime library\n' >&2
        exit 65
    fi
    printf '%s\n' "$libs" | sed -E 's/ \(0x[0-9a-fA-F]+\)$//'
} > "$root/BUILD_RUNTIME.txt"
(
    cd "$root"
    sha256sum bin/forma-ide bin/forma-db bin/forma-http bin/forma-review bin/forma-ext bin/forma-lang bin/forma-ask bin/forma-search LICENSE NOTICE SOURCE_COMMIT BUILD_RUNTIME.txt > SHA256SUMS
)
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$(git show -s --format=%ct "$rev")" -czf "$archive" -C "$stage" forma-ide
python3 -c 'import os, sys; os.link(sys.argv[1], sys.argv[2], follow_symlinks=False)' "$archive" "$dest"
sha256sum "$dest"
