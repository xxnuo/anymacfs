#!/bin/sh
set -eu

export PATH="/usr/local/bin:/usr/local/sbin:/usr/sbin:/usr/bin:/sbin:/bin"

mkdir -p /run/anymacfs 2>/dev/null || true

if [ "$#" -eq 0 ]; then
    exec /usr/local/bin/anymacfs mount
fi

case "$1" in
    list|mount|unmount|status|shell|web|serve|app|cache|bench|probe|help|--help|-h|--version|-V)
        exec /usr/local/bin/anymacfs "$@"
        ;;
    ""|-*)
        exec /usr/local/bin/anymacfs mount "$@"
        ;;
    *)
        exec /usr/local/bin/anymacfs mount "$@"
        ;;
esac
