class Amdora < Formula
  desc "Run Apple Silicon (arm64) Mach-O apps and binaries on Intel Macs"
  homepage "https://github.com/flakesonnix/Amdora"
  url "https://github.com/flakesonnix/Amdora/archive/3524cd33612d2315392590b9bbcb2a205b029618.tar.gz"
  sha256 "054b4633262105227fea9415a7f3b5b7e5e1bc778af75e30833292f8b2b6ef87"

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
