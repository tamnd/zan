#!/bin/sh
# Write the Homebrew formula and the Scoop manifest of a release.
#
#   installer/packages.sh <version> <sha256.sum> <output directory>
#
# It writes zan.rb for tamnd/homebrew-tap (Formula/zan.rb) and zan.json for
# tamnd/scoop-bucket (bucket/zan.json).

set -eu

if [ $# -ne 3 ]; then
    echo "usage: packages.sh <version> <sha256.sum> <output directory>" >&2
    exit 2
fi

version="${1#v}"
sums="$2"
out="$3"
base="https://github.com/tamnd/zan/releases/download/v$version"

# Print the SHA-256 of an archive.
sha() {
    sum="$(tr -d '\r' < "$sums" | awk -v f="$1" '{ sub(/^\*/, "", $2) } $2 == f { print $1 }')"
    if [ "${#sum}" -ne 64 ]; then
        echo "packages.sh: $sums has no checksum for $1" >&2
        exit 1
    fi
    echo "$sum"
}

mac_arm="$(sha zan-aarch64-apple-darwin.tar.gz)"
mac_intel="$(sha zan-x86_64-apple-darwin.tar.gz)"
linux_arm="$(sha zan-aarch64-unknown-linux-musl.tar.gz)"
linux_intel="$(sha zan-x86_64-unknown-linux-musl.tar.gz)"
windows="$(sha zan-x86_64-pc-windows-msvc.zip)"

mkdir -p "$out"

cat > "$out/zan.rb" <<END
class Zan < Formula
  desc "Install Lean 4, manage its versions and get Mathlib ready to use"
  homepage "https://zan.tamnd.com"
  license any_of: ["MIT", "Apache-2.0"]

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    on_arm do
      url "$base/zan-aarch64-apple-darwin.tar.gz"
      sha256 "$mac_arm"
    end
    on_intel do
      url "$base/zan-x86_64-apple-darwin.tar.gz"
      version "$version"
      sha256 "$mac_intel"
    end
  end

  on_linux do
    on_arm do
      url "$base/zan-aarch64-unknown-linux-musl.tar.gz"
      sha256 "$linux_arm"
    end
    on_intel do
      url "$base/zan-x86_64-unknown-linux-musl.tar.gz"
      version "$version"
      sha256 "$linux_intel"
    end
  end

  conflicts_with "elan-init", because: "both install \`lean\` and \`lake\` executables"

  # zan picks its role from the name it runs under.
  PROXIES = %w[zanx lean lake leanc leanmake leanchecker lean-beam lean-beam-mcp].freeze

  def install
    bin.install "zan"
    PROXIES.each { |name| (bin/name).make_link(bin/"zan") }
    generate_completions_from_executable(bin/"zan", "generate-shell-completion")
  end

  def caveats
    <<~EOS
      To start: zan new hello
      To update zan: brew upgrade zan
    EOS
  end

  test do
    assert_match "zan #{version}", shell_output("#{bin}/zan --version")
  end
end
END

cat > "$out/zan.json" <<END
{
    "version": "$version",
    "description": "Install Lean 4, manage its versions and get Mathlib ready to use",
    "homepage": "https://zan.tamnd.com",
    "license": "MIT|Apache-2.0",
    "architecture": {
        "64bit": {
            "url": "$base/zan-x86_64-pc-windows-msvc.zip",
            "hash": "$windows",
            "extract_dir": "zan-x86_64-pc-windows-msvc",
            "bin": ["zan.exe", "lean.exe", "lake.exe", "leanc.exe", "leanmake.exe", "leanchecker.exe"]
        },
        "arm64": {
            "url": "$base/zan-x86_64-pc-windows-msvc.zip",
            "hash": "$windows",
            "extract_dir": "zan-x86_64-pc-windows-msvc",
            "bin": ["zan.exe", "lean.exe", "lake.exe", "leanc.exe", "leanmake.exe", "leanchecker.exe"]
        }
    },
    "pre_install": "foreach (\$name in 'lean', 'lake', 'leanc', 'leanmake', 'leanchecker') { New-Item -ItemType HardLink -Path \"\$dir\\\\\$name.exe\" -Target \"\$dir\\\\zan.exe\" | Out-Null }",
    "checkver": "github",
    "autoupdate": {
        "architecture": {
            "64bit": {
                "url": "https://github.com/tamnd/zan/releases/download/v\$version/zan-x86_64-pc-windows-msvc.zip"
            },
            "arm64": {
                "url": "https://github.com/tamnd/zan/releases/download/v\$version/zan-x86_64-pc-windows-msvc.zip"
            }
        }
    }
}
END
