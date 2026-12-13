#!/bin/sh
# C++ counterpart of cc-shim.sh — see that file for why --sysroot is explicit.
set -eu

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NDK_DIR="${PUNKTFUNK_WEBOS_NDK:-$REPO_ROOT/.toolchains/arm-webos-linux-gnueabi_sdk-buildroot}"

# Drop host -L paths the cross wrapper rejects, as in cc-shim.sh.
n=$#
while [ "$n" -gt 0 ]; do
    arg=$1
    shift
    n=$((n - 1))
    case "$arg" in
    -L/usr/local/lib | -L/usr/lib | -L/lib) ;;
    -L)
        next=$1
        shift
        n=$((n - 1))
        case "$next" in
        /usr/local/lib | /usr/lib | /lib) ;;
        *) set -- "$@" "$arg" "$next" ;;
        esac
        ;;
    *) set -- "$@" "$arg" ;;
    esac
done

exec "$NDK_DIR/bin/arm-webos-linux-gnueabi-g++" \
    --sysroot="$NDK_DIR/arm-webos-linux-gnueabi/sysroot" "$@"
