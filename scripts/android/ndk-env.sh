#!/bin/sh
# Symlink NDK tools to the plain target-prefixed names cc-rs expects.
set -e
TC="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
OUT="$PWD/ndk-bin"
mkdir -p "$OUT"
ln -sf "$TC/aarch64-linux-android26-clang"   "$OUT/aarch64-linux-android-clang"
ln -sf "$TC/aarch64-linux-android26-clang++" "$OUT/aarch64-linux-android-clang++"
ln -sf "$TC/llvm-ar"                         "$OUT/aarch64-linux-android-ar"
ln -sf "$TC/llvm-ranlib"                     "$OUT/aarch64-linux-android-ranlib"
echo "$OUT"
