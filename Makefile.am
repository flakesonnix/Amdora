AM_CFLAGS = -O2 -g -Wall -Wextra -Wno-unused-parameter -arch x86_64 -isysroot $(SDK)

bin_PROGRAMS = tl
tl_SOURCES = src/memory.c src/loader.c src/interp.c src/hostcall.c src/main.c src/tl.h
tl_LDADD = host_call.o

host_call.o: src/host_call.s
	$(CC) $(AM_CFLAGS) -c $(srcdir)/src/host_call.s -o $@

all-local: tl-run tl-info tl-list-imports

tl-run tl-info tl-list-imports: tl
	cp tl $@

install-exec-hook:
	for b in tl-run tl-info tl-list-imports; do cp $(DESTDIR)$(bindir)/tl $(DESTDIR)$(bindir)/$$b; done

clean-local:
	rm -f tl-run tl-info tl-list-imports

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
