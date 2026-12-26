class Amdora < Formula
  desc "Run Apple Silicon (arm64) Mach-O apps and binaries on Intel Macs"
  homepage "https://github.com/flakesonnix/Amdora"
  url "https://github.com/flakesonnix/Amdora/archive/33bb5c3cd8759179c9be489ecc7c7f6294d42c55.tar.gz"
  sha256 "ba59d6300bbbf112ed214ba99e3a450ed38eb535358e5fa99bb6b0e569cab8d0"
  version "0.5.0"

  # The translator itself must run natively on Intel; on Apple Silicon
  # arm64 binaries run directly and Amdora is unnecessary.
  depends_on arch: :x86_64
  depends_on :macos
  depends_on "rust" => :build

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
