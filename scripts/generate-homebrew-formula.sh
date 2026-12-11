#!/usr/bin/env bash
set -euo pipefail

# Generate Formula/slim-emu.rb for mrmike/homebrew-tap from a release tag and SHA256SUMS file.
#
# Usage:
#   ./scripts/generate-homebrew-formula.sh --tag v0.1.1 --checksums SHA256SUMS [--repo mrmike/slimemu] [--out Formula/slim-emu.rb]

REPO="mrmike/slimemu"
TAG=""
CHECKSUMS=""
OUT=""

usage() {
  cat <<'EOF'
Usage: generate-homebrew-formula.sh --tag <vX.Y.Z> --checksums <SHA256SUMS> [--repo <owner/name>] [--out <path>]

Options:
  --tag <tag>           Release tag (e.g. v0.1.1) [required]
  --checksums <path>    Path to SHA256SUMS file produced by release.yml [required]
  --repo <owner/name>   GitHub repository hosting release assets (default: mrmike/slimemu)
  --out <path>          Output path for the generated Ruby formula (default: stdout)
  -h, --help            Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --tag)
      TAG="$2"
      shift 2
      ;;
    --checksums)
      CHECKSUMS="$2"
      shift 2
      ;;
    --repo)
      REPO="$2"
      shift 2
      ;;
    --out)
      OUT="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [ -z "$TAG" ]; then
  echo "Error: --tag is required (e.g. --tag v0.1.1)" >&2
  exit 1
fi

if [ -z "$CHECKSUMS" ] || [ ! -f "$CHECKSUMS" ]; then
  echo "Error: --checksums must point to an existing SHA256SUMS file" >&2
  exit 1
fi

lookup_sha() {
  local filename="$1"
  local sha
  sha="$(awk -v file="$filename" '$2 == file || $2 == "*" file { print $1; exit }' "$CHECKSUMS")"
  if [ -z "$sha" ]; then
    echo "Error: missing checksum for $filename in $CHECKSUMS" >&2
    exit 1
  fi
  printf '%s' "$sha"
}

SHA_DARWIN_ARM64="$(lookup_sha "slim-emu-aarch64-apple-darwin.tar.gz")"
SHA_LINUX_ARM64="$(lookup_sha "slim-emu-aarch64-unknown-linux-gnu.tar.gz")"
SHA_LINUX_X64="$(lookup_sha "slim-emu-x86_64-unknown-linux-gnu.tar.gz")"

BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

render_formula() {
  cat <<EOF
class SlimEmu < Formula
  desc "Fast, headless Android emulator built in Rust with ~2s snapshot boot and MCP"
  homepage "https://slimemu.dev"
  license "Apache-2.0"

  depends_on "zstd"

  on_macos do
    depends_on arch: :arm64
    depends_on macos: :sonoma

    on_arm do
      url "${BASE_URL}/slim-emu-aarch64-apple-darwin.tar.gz"
      sha256 "${SHA_DARWIN_ARM64}"
    end
  end

  on_linux do
    on_arm do
      url "${BASE_URL}/slim-emu-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "${SHA_LINUX_ARM64}"
    end

    on_intel do
      url "${BASE_URL}/slim-emu-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "${SHA_LINUX_X64}"
    end
  end

  def install
    if OS.mac?
      bin.install "slim-emu", "slim-emud", "slim-emu-vz"
      pkgshare.install "slim-emu-vz.entitlements"
      system "/usr/bin/codesign", "--entitlements", pkgshare/"slim-emu-vz.entitlements",
             "--force", "-s", "-", bin/"slim-emu-vz"
    else
      libexec.install "slim-emu", "slim-emud", "crosvm"
      bin.install_symlink libexec/"slim-emu", libexec/"slim-emud"
    end
  end

  def caveats
    <<~EOS
      To pull and prewarm the Android 16 image (~2s snapshot boot):
        slim-emu image pull android-36 --prewarm

      Verify your host setup:
        slim-emu doctor
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/slim-emu --version")
    output = shell_output("#{bin}/slim-emu doctor --json")
    assert_match "default_backend", output
    if OS.mac?
      assert_match "slim-emu-vz", output
    else
      assert_match "crosvm", output
    end
  end
end
EOF
}

if [ -n "$OUT" ]; then
  mkdir -p "$(dirname "$OUT")"
  render_formula > "$OUT"
else
  render_formula
fi
