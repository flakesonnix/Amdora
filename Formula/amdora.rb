class Amdora < Formula
  desc "Run Apple Silicon (arm64) Mach-O apps and binaries on Intel Macs"
  homepage "https://github.com/flakesonnix/Amdora"
  url "https://github.com/flakesonnix/Amdora/archive/0c2859c572b2033206f1fe28d0ee4629debc1e6e.tar.gz"
  sha256 "c077c1bea143883b8a3384cac80a70a8ce6d751067f3369f4c3b60c7c83b7da5"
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
