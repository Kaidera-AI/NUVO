# Copyright 2026 Kaidera AI
# SPDX-License-Identifier: Apache-2.0
# Draft for Kaidera-AI/homebrew-nuvo. Confirm the tap name before use.

class Nuvo < Formula
  desc "Native harness for admitted work and sealed execution receipts"
  homepage "https://github.com/Kaidera-AI/NUVO"
  version "0.1.0"
  license "Apache-2.0"

  on_linux do
    depends_on arch: :x86_64
    url "https://github.com/Kaidera-AI/NUVO/releases/download/v0.1.0/nuvo-0.1.0-x86_64-linux.tar.gz"
    # Replace with the exact Linux entry from the verified, signed SHA256SUMS.
    sha256 "PENDING_SIGNED_LINUX_ARCHIVE_SHA256"
  end

  on_macos do
    depends_on arch: :arm64
    url "https://github.com/Kaidera-AI/NUVO/releases/download/v0.1.0/nuvo-0.1.0-arm64-macos.zip"
    # Replace with the exact stapled-bundle archive entry from that same list.
    sha256 "PENDING_SIGNED_MACOS_ARCHIVE_SHA256"
  end

  def install
    if OS.mac?
      libexec.install "Nuvo.app"
      system "/usr/bin/codesign", "--verify", "--deep", "--strict", libexec/"Nuvo.app"
      bin.install_symlink libexec/"Nuvo.app/Contents/MacOS/nuvo"
    else
      bin.install "nuvo"
    end
    pkgshare.install "LICENSE", "NOTICE", "release.json"
  end

  test do
    assert_equal "nuvo #{version}", shell_output("#{bin}/nuvo --version").strip
  end
end
