# Homebrew formula for OpenAgentHarness (oah), installing the
# prebuilt release binaries. The sha256 values are the release's
# own SHA256SUMS for v0.3.2 — the same hashes install.sh verifies.
#
# This file lives in the project repo as the canonical draft.
# To publish the tap, copy it into a `homebrew-oah` repository
# (see packaging/README.md) — then:
#
#   brew install Sangeeth-Talluri/oah/oah
#
class Oah < Formula
  desc "Model-agnostic agent harness with an Agent Graph, gates, and verifiable runs"
  homepage "https://github.com/Sangeeth-Talluri/open-agent-harness"
  version "0.3.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/Sangeeth-Talluri/open-agent-harness/releases/download/v0.3.2/oah-0.3.2-aarch64-apple-darwin.tar.gz"
      sha256 "7c7b9c3f15d180c51353add3c5c54da2434acf474e9f55e381ada8e6a6cb4b4f"
    end

    on_intel do
      url "https://github.com/Sangeeth-Talluri/open-agent-harness/releases/download/v0.3.2/oah-0.3.2-x86_64-apple-darwin.tar.gz"
      sha256 "cc74c70061d8675d499e15d3ba300512c694c8008340d33019fb511c705d5753"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/Sangeeth-Talluri/open-agent-harness/releases/download/v0.3.2/oah-0.3.2-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "d275416ec80ddcedc9f434cb8d08619cfbfdd88dcb5070f19d7f9078d09579aa"
    end
  end

  def install
    # Release tarballs wrap the binary in oah-<version>-<target>/.
    bin.install Dir["oah-*/oah"].first => "oah"
  end

  test do
    assert_match "OpenAgentHarness", shell_output("#{bin}/oah --help")
  end
end
