#!/bin/sh
# Generate wrapper scripts for the plain target-prefixed names cc-rs expects.
set -e
TC="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
OUT="$PWD/ndk-bin"
mkdir -p "$OUT"
ls "$TC" | head -40 >&2
cat > "$OUT/aarch64-linux-android-clang" <<SH
#!/bin/sh
exec "$TC/clang" --target=aarch64-linux-android26 "\$@"
SH
cat > "$OUT/aarch64-linux-android-clang++" <<SH
#!/bin/sh
exec "$TC/clang++" --target=aarch64-linux-android26 "\$@"
SH
ln -sf "$TC/llvm-ar"     "$OUT/aarch64-linux-android-ar"
ln -sf "$TC/llvm-ranlib" "$OUT/aarch64-linux-android-ranlib"
chmod +x "$OUT"/aarch64-linux-android-clang*
"$OUT/aarch64-linux-android-clang" --version | head -1 >&2
echo "$OUT"
