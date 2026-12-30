#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)
binary="$repo_root/target/release/termibble"

skip_build=0
argc=$#
i=0
while [ "$i" -lt "$argc" ]; do
    arg=$1
    shift
    case "$arg" in
        --skip-build)
            skip_build=1
            ;;
        *)
            set -- "$@" "$arg"
            ;;
    esac
    i=$((i + 1))
done

cd "$repo_root"
if [ "$skip_build" -eq 0 ]; then
    cargo build --release
fi

if [ ! -x "$binary" ]; then
    echo "termibble install: built binary not found at $binary (run without --skip-build first)" >&2
    exit 1
fi

exec "$binary" install "$@"
