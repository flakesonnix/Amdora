#!/bin/sh
set -e
SDK=$(xcrun --sdk macosx --show-sdk-path)
mkdir -p "$BUILDDIR/testdata"
for f in "$SRCDIR"/tests-src/*.c; do
  n=$(basename "$f" .c)
  clang -target arm64-apple-macosx13.0 -isysroot "$SDK" -O2 -Wall -fno-builtin -fno-stack-protector -o "$BUILDDIR/testdata/$n.arm64" "$f"
done
for f in hello fib args; do
  clang -target arm64-apple-macosx13.0 -isysroot "$SDK" -nostdlib -static -DTL_NOSTDLIB -fno-builtin -fno-stack-protector -O0 -Wall -Wl,-e,__start -o "$BUILDDIR/testdata/$f.nostdlib.arm64" "$SRCDIR/tests-src/$f.c"
done
"$BUILDDIR/tl" info "$BUILDDIR/testdata/hello.arm64" >/dev/null
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/hello.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/hello.nostdlib.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/fib.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/fib.nostdlib.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/args.arm64" one "two three"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/args.nostdlib.arm64" one "two three"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/malloc_test.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/float_test.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/neon_test.arm64"
"$BUILDDIR/tl-run" "$BUILDDIR/testdata/thread_test.arm64"
echo OK
