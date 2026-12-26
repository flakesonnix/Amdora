class Amdora < Formula
  desc "Run Apple Silicon (arm64) Mach-O apps and binaries on Intel Macs"
  homepage "https://github.com/flakesonnix/Amdora"
  url "https://github.com/flakesonnix/Amdora/archive/0dafaa66282640cc9c1addf5079b830bb341b37c.tar.gz"
  sha256 "50b7cffd65f4ff599f6651d44fe4cff8ed792a42f4f5028ffe2359567314e2b7"
  version "0.2.0"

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
