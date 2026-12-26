class Amdora < Formula
  desc "Run Apple Silicon (arm64) Mach-O apps and binaries on Intel Macs"
  homepage "https://github.com/flakesonnix/Amdora"
  url "https://github.com/flakesonnix/Amdora/archive/572da592a6d0353fa2fb83127ddffd38c2dea61e.tar.gz"
  sha256 "bf135e1a74050949fca62d7e648f8e1a05800df3e266e2bcfaf8a3f371ecfe69"
  version "0.3.0"

  # The translator itself must run natively on Intel; on Apple Silicon
  # arm64 binaries run directly and Amdora is unnecessary.
  depends_on arch: :x86_64
  depends_on :macos

  def install
    system "make", "all"
    bin.install "tl", "tl-run", "tl-info", "tl-list-imports"
  end

  test do
    (testpath/"hello.c").write <<~C
      #include <stdio.h>
      int main(void) { printf("hi arm64 %d\\n", 42); return 7; }
    C
    system "clang", "-target", "arm64-apple-macosx13.0", "-o", "hello.arm64", "hello.c"
    assert_equal "hi arm64 42\n", shell_output("#{bin}/tl-run hello.arm64 || test $? -eq 7")
  end
end
