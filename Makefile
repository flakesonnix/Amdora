CC ?= clang
CFLAGS ?= -O2 -g -Wall -Wextra -Wno-unused-parameter -arch x86_64
SDK := $(shell xcrun --sdk macosx --show-sdk-path)
CFLAGS += -isysroot $(SDK)

all: tl tl-run tl-info tl-list-imports

tl: src/tl.c src/host_call.s
	$(CC) $(CFLAGS) -o $@ src/tl.c src/host_call.s -ldl

tl-run: tl
	cp tl tl-run

tl-info: tl
	cp tl tl-info

tl-list-imports: tl
	cp tl tl-list-imports

guest-tests:
	mkdir -p testdata
	for f in tests-src/*.c; do n=$$(basename $$f .c); $(CC) -target arm64-apple-macosx13.0 -isysroot $(SDK) -O2 -Wall -fno-builtin -fno-stack-protector -o testdata/$$n.arm64 $$f || exit 1; done
	for f in hello fib args; do $(CC) -target arm64-apple-macosx13.0 -isysroot $(SDK) -nostdlib -static -DTL_NOSTDLIB -fno-builtin -fno-stack-protector -O0 -Wall -Wl,-e,__start -o testdata/$$f.nostdlib.arm64 tests-src/$$f.c || exit 1; done

test: all guest-tests
	./tl info testdata/hello.arm64
	./tl-run testdata/hello.arm64
	./tl-run testdata/hello.nostdlib.arm64
	./tl-run testdata/fib.arm64
	./tl-run testdata/fib.nostdlib.arm64
	./tl-run testdata/args.arm64 one "two three"
	./tl-run testdata/args.nostdlib.arm64 one "two three"
	./tl-run testdata/malloc_test.arm64
	./tl-run testdata/float_test.arm64
	./tl-run testdata/neon_test.arm64
	./tl-run testdata/thread_test.arm64
	@echo OK

clean:
	rm -f tl tl-run tl-info tl-list-imports

.PHONY: all clean guest-tests test
