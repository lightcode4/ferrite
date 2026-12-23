# Ferrite: NTFS read-write for macOS without a kernel extension.
#
# This is the development formula: `brew install --HEAD` clones `main` and builds it, which needs no
# release and no checksum to be invented. The stable formula is generated at release time by
# `scripts/brew-formula.sh <tag>`, which downloads that tag's tarball and puts its real `sha256` in
# place of this paragraph — a hash nobody computed is worse than no stable URL at all.
#
# `cargo install` puts one binary on the PATH. The menu-bar app is in the `.dmg`; this is the part
# that mounts, reads, writes and verifies.
class Ferrite < Formula
  desc "NTFS read-write for macOS without a kernel extension or a privileged daemon"
  homepage "https://github.com/lightcode4/ferrite"
  license "MIT"
  head "https://github.com/lightcode4/ferrite.git", branch: "main"

  depends_on :macos
  depends_on "rust" => :build

  def install
    # One crate is the binary; the workspace's other crates are its libraries.
    system "cargo", "install", *std_cargo_args(path: "crates/ferrite-cli")
  end

  test do
    # A volume is the honest smoke test: make one, read its own label back, verify it deeply, and
    # check that a path which is not a volume is an error rather than a panic.
    system bin/"ferrite", "image", "create", "#{testpath}/v.img", "--size", "8388608", "--label", "HELLO"
    assert_match "HELLO", shell_output("#{bin}/ferrite info #{testpath}/v.img --json")
    assert_match "clean", shell_output("#{bin}/ferrite verify #{testpath}/v.img --deep")
    assert_match "i/o error", shell_output("#{bin}/ferrite info #{testpath}/nope.img 2>&1", 5)
  end
end
