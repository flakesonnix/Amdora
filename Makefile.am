AM_CFLAGS = -O2 -g -Wall -Wextra -Wno-unused-parameter -arch x86_64 -isysroot $(SDK)

# Default build is the Rust port (Cargo workspace at the repo root; the
# interpreter/loader/hostcall slices live in rust-port/*.rs, assembled by
# src/lib.rs). The C sources in src/*.c remain in-tree as the reference
# oracle but are no longer compiled by default.
.PHONY: cargo-build FORCE

all-local: cargo-build tl-run tl-info tl-list-imports

cargo-build: FORCE
	SDKROOT="$(SDK)" $(CARGO) build --manifest-path "$(srcdir)/Cargo.toml" --target-dir "$(abs_builddir)/target" --target x86_64-apple-darwin --profile release
	cp "$(abs_builddir)/target/x86_64-apple-darwin/release/tl" "$(abs_builddir)/tl"

tl-run tl-info tl-list-imports: cargo-build
	cp tl $@

install-exec-hook:
	$(INSTALL_PROGRAM) "$(abs_builddir)/target/x86_64-apple-darwin/release/tl" "$(DESTDIR)$(bindir)/tl"
	for b in tl-run tl-info tl-list-imports; do cp "$(DESTDIR)$(bindir)/tl" "$(DESTDIR)$(bindir)/$$b"; done

clean-local:
	rm -f tl-run tl-info tl-list-imports
	rm -rf $(abs_builddir)/target

TESTS_ENVIRONMENT = SRCDIR='$(abs_srcdir)' BUILDDIR='$(abs_builddir)'
TESTS = tests/run-tests.sh

test: check
.PHONY: test guests app

guests:
	mkdir -p testdata
	for f in tests-src/*.c; do n=$$(basename $$f .c); clang -target arm64-apple-macosx13.0 -isysroot $(SDK) $(AM_CFLAGS) -fno-builtin -fno-stack-protector -o testdata/$$n.arm64 $$f; done
	for f in hello fib args; do clang -target arm64-apple-macosx13.0 -isysroot $(SDK) -nostdlib -static -DTL_NOSTDLIB -fno-builtin -fno-stack-protector -O0 -Wall -Wl,-e,__start -o testdata/$$f.nostdlib.arm64 tests-src/$$f.c; done

app:
	mkdir -p build/MiniApp.app/Contents/MacOS
	clang -target arm64-apple-macosx13.0 -isysroot $(SDK) -O2 -o build/MiniApp.app/Contents/MacOS/MiniApp apps/MiniApp/main.m -framework Cocoa
	cp apps/MiniApp/Info.plist build/MiniApp.app/Contents/Info.plist
	codesign --force --sign - build/MiniApp.app 2>/dev/null || true
	@echo "Built build/MiniApp.app - run with: ./tl-run build/MiniApp.app"

FORCE:
