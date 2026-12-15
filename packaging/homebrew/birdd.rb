# Homebrew formula for birdd, published in the tap dajovel/homebrew-tap as Formula/birdd.rb.
# Install: brew install dajovel/tap/birdd
#
# packaging/homebrew/render-formula.sh writes the version and the checksums from a
# release's .sha256 files; the release workflow attaches the result (birdd.rb) to
# each GitHub Release. The zero checksums below are placeholders until then.
class Birdd < Formula
  desc "Headless supervisor for named agent panes (bird CLI and birdd daemon)"
  homepage "https://github.com/dajovel/birdd"
  version "0.1.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/dajovel/birdd/releases/download/v0.1.0/birdd-0.1.0-macos-arm64.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # macos-arm64
    end
    on_intel do
      url "https://github.com/dajovel/birdd/releases/download/v0.1.0/birdd-0.1.0-macos-x86_64.tar.gz"
      sha256 "0000000000000000000000000000000000000000000000000000000000000000" # macos-x86_64
    end
  end

  depends_on :macos

  def install
    # bird starts the birdd that sits next to it, so both go into the same bin.
    bin.install "bird", "birdd"
  end

  def caveats
    <<~EOS
      Bird does nothing until it is enabled:
        bird enable
        bird daemon start
        bird status
    EOS
  end

  test do
    assert_match "headless agent panes", shell_output("#{bin}/bird help")
  end
end
