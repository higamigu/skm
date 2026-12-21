class Skm < Formula
  desc "Agent-agnostic skills manager for AI coding agents"
  homepage "https://github.com/higamigu/skm"
  version "{{VERSION}}"
  license "MIT OR Apache-2.0"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/higamigu/skm/releases/download/v#{version}/skm-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "{{SHA256_AARCH64_APPLE_DARWIN}}"
    else
      url "https://github.com/higamigu/skm/releases/download/v#{version}/skm-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "{{SHA256_X86_64_APPLE_DARWIN}}"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/higamigu/skm/releases/download/v#{version}/skm-#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "{{SHA256_AARCH64_UNKNOWN_LINUX_GNU}}"
    else
      url "https://github.com/higamigu/skm/releases/download/v#{version}/skm-#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "{{SHA256_X86_64_UNKNOWN_LINUX_GNU}}"
    end
  end

  def install
    bin.install "skm"
  end

  test do
    system "#{bin}/skm", "--version"
  end
end
