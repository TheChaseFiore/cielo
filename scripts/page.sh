#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 Chase Fiore
#
# Builds the routing page into one directory, for
#   anyway-route run --interface <address> --web <port> --page DIR
# The page's own index.html, page.css and page.mjs (page/), and beside them
# anyway-control-web's WebAssembly module and its wasm-bindgen glue
# (anyway_control_web_bg.wasm, anyway_control_web.js; --target web), built
# from tools/anyway-route-page; and a gzip -9 copy of each (name.gz), which
# the engine sends to a browser that takes gzip. Prints each file's size.
#
#   scripts/page.sh [DIR]    (default: target/page)
#   scripts/page.sh --embed  writes it to tools/anyway-route-cli/page, the
#                            copy built into the program (checked in), and
#                            tools/anyway-route-cli/page-inputs.txt, the record
#                            of what it was built from, which cargo test checks
#   scripts/page.sh --check  builds it in a fresh directory and compares it,
#                            byte for byte, with that copy; exits 1 if any
#                            file differs (CI runs this)
#
# Reproducible: built with the Rust toolchain PAGE_TOOLCHAIN names (by
# default the one below, rustup +toolchain), source paths remapped
# (--remap-path-prefix: the workspace to /anyway-route, the Cargo home to
# /cargo, the standard library's sources to /rustc/<commit> whether or not
# rust-src is installed), wasm-bindgen's name and producers sections removed, gzip -n. So
# the same source gives the same bytes on any machine (measured: Linux
# laptop and CI).
#
# Only the ten names it writes are removed and written in DIR; a DIR holding
# anything else is refused, and so is a symbolic link. Needs the target
# wasm32-unknown-unknown (rustup target add wasm32-unknown-unknown) and the
# wasm-bindgen CLI of the version in Cargo.lock
# (cargo install --locked wasm-bindgen-cli --version <that version>), on the
# PATH or named by WASM_BINDGEN. Plain bash 3.2 and POSIX tools (macOS).
set -euo pipefail
here="$PWD"
cd "$(dirname "${BASH_SOURCE[0]}")/.."
root="$PWD"
NAMES=(index.html page.css page.mjs anyway_control_web.js anyway_control_web_bg.wasm)
# The toolchain the page is built with: the workspace's rust-version, so that
# it does not move with stable (a new rustc gives other bytes).
toolchain="${PAGE_TOOLCHAIN:-1.88}"
embedded="$root/tools/anyway-route-cli/page"

mode=build
case "${1:-}" in
    --embed) mode=embed; set -- "$embedded" ;;
    --check) mode=check ;;
esac
if [ "$mode" = check ]; then
    fresh="$(mktemp -d)"
    trap 'rm -rf -- "$fresh"' EXIT
    "$root/scripts/page.sh" "$fresh/page" >/dev/null
    bad=0
    for n in "${NAMES[@]}"; do
        for f in "$n" "$n.gz"; do
            if ! cmp -s -- "$fresh/page/$f" "$embedded/$f"; then
                echo "differs: tools/anyway-route-cli/page/$f" >&2
                bad=1
            fi
        done
    done
    extra="$(cd "$embedded" && ls -A)"
    for e in $extra; do
        ok=no
        for n in "${NAMES[@]}"; do
            if [ "$e" = "$n" ] || [ "$e" = "$n.gz" ]; then ok=yes; fi
        done
        if [ "$ok" = no ]; then echo "not built: tools/anyway-route-cli/page/$e" >&2; bad=1; fi
    done
    if [ "$bad" = 1 ]; then
        echo "error: the page built into the program is not the page built from this source; run scripts/page.sh --embed and commit tools/anyway-route-cli/page" >&2
        exit 1
    fi
    echo "the page built into the program matches its source (toolchain $toolchain)"
    exit 0
fi

out="${1:-${CARGO_TARGET_DIR:-$root/target}/page}"
case "$out" in
    /*) ;;
    *) out="$here/$out" ;;
esac
if [ -L "$out" ]; then
    echo "error: $out is a symbolic link; give the directory itself" >&2
    exit 1
fi
if [ -e "$out" ] && [ ! -d "$out" ]; then
    echo "error: $out exists and is not a directory" >&2
    exit 1
fi
if [ -d "$out" ]; then
    for entry in "$out"/* "$out"/.[!.]* "$out"/..?*; do
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        name="${entry##*/}"
        ok=no
        for n in "${NAMES[@]}"; do
            if [ "$name" = "$n" ] || [ "$name" = "$n.gz" ]; then ok=yes; fi
        done
        if [ "$ok" = no ] || [ -L "$entry" ] || [ ! -f "$entry" ]; then
            echo "error: $out holds $name, which this does not build; nothing was changed. Choose an empty or previously built directory." >&2
            exit 1
        fi
    done
fi

if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
    . "$HOME/.cargo/env"
fi
targets="$(rustup "+$toolchain" target list --installed 2>/dev/null || true)"
if ! grep -qx 'wasm32-unknown-unknown' <<<"$targets"; then
    echo "error: the toolchain $toolchain with the target wasm32-unknown-unknown is not installed (rustup toolchain install $toolchain --profile minimal --target wasm32-unknown-unknown)" >&2
    exit 1
fi
want="$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)"
bindgen="${WASM_BINDGEN:-}"
if [ -z "$bindgen" ]; then
    if command -v wasm-bindgen >/dev/null 2>&1; then
        bindgen="$(command -v wasm-bindgen)"
    else
        for c in "$HOME/.cache/anyway-control-wasm-tools/bin/wasm-bindgen" "$HOME/.cache/primo-wasm-tools/bin/wasm-bindgen"; do
            if [ -x "$c" ]; then bindgen="$c"; break; fi
        done
    fi
fi
if [ -z "$bindgen" ]; then
    echo "error: the wasm-bindgen CLI $want was not found (cargo install --locked wasm-bindgen-cli --version $want, or name it in WASM_BINDGEN)" >&2
    exit 1
fi
have="$("$bindgen" --version | awk '{ print $2 }')"
if [ "$have" != "$want" ]; then
    echo "error: $bindgen is wasm-bindgen $have; Cargo.lock has $want" >&2
    exit 1
fi

target_dir="${CARGO_TARGET_DIR:-$root/target}"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
cargo_home="$(cd "$cargo_home" && pwd -P)"
# Its own target directory, so that these flags never rebuild the native one.
wasm_target="$target_dir/page-wasm"
# The standard library's sources, when the rust-src component is installed, are named by
# their place on this machine; without it, as /rustc/<commit>. Named so either way.
sysroot="$(rustc "+$toolchain" --print sysroot)"
commit="$(rustc "+$toolchain" -vV | awk '/^commit-hash:/ { print $2 }')"
RUSTFLAGS="--remap-path-prefix=$root=/anyway-route --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$sysroot/lib/rustlib/src/rust=/rustc/$commit" \
    CARGO_TARGET_DIR="$wasm_target" \
    cargo "+$toolchain" build -q --locked -p anyway-route-page --profile wasm-release --target wasm32-unknown-unknown
pkg="$target_dir/anyway-route-page-pkg"
rm -rf -- "$pkg"
"$bindgen" --target web --out-name anyway_control_web --no-typescript \
    --remove-name-section --remove-producers-section \
    --out-dir "$pkg" "$wasm_target/wasm32-unknown-unknown/wasm-release/anyway_route_page.wasm"

mkdir -p -- "$out"
for n in "${NAMES[@]}"; do rm -f -- "$out/$n" "$out/$n.gz"; done
cp -- page/index.html page/page.css page/page.mjs "$out/"
cp -- "$pkg/anyway_control_web_bg.wasm" "$out/"
# The glue is generated from anyway-control-web (AGPL-3.0-or-later), which wasm-bindgen
# writes without a header; scripts/check-licence-notice.sh asks for one in every .js file.
{
    printf '%s\n' '// SPDX-License-Identifier: AGPL-3.0-or-later' \
        '// Copyright (C) 2026 Chase Fiore' \
        '// Generated by wasm-bindgen from anyway-control-web and anyway-route-page (scripts/page.sh).' ''
    cat -- "$pkg/anyway_control_web.js"
} >"$out/anyway_control_web.js"
size() { stat -c %s "$1" 2>/dev/null || stat -f %z "$1"; }
printf '%-28s %10s %10s\n' file raw gzip-9
for n in "${NAMES[@]}"; do
    # -n: no name or time in the header, so the same input gives the same bytes.
    gzip -9 -n -c "$out/$n" >"$out/$n.gz"
    printf '%-28s %10d %10d\n' "$n" "$(size "$out/$n")" "$(size "$out/$n.gz")"
done
if [ "$mode" = embed ]; then
    # The record cargo test checks: the inputs above and a hash of each file written.
    ANYWAY_ROUTE_WRITE_PAGE_INPUTS=1 cargo test -q --locked -p anyway-route-cli --bin anyway-route \
        page::tests::the_embedded_page_records_what_it_was_built_from >/dev/null
    echo "recorded in tools/anyway-route-cli/page-inputs.txt"
fi
echo "page built in $out (wasm-bindgen $have); serve it with"
echo "  anyway-route run --interface <address> --web <port> --page $out"
