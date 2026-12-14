#!/usr/bin/env python3
"""Generate the Homebrew formula for a crabcrop release.

Usage: python3 scripts/release_formula.py X.Y.Z sha256.sum > crabcrop.rb

Reads the release's sha256.sum (published by cargo-dist with the release)
and fills the macOS and Linux blocks for both architectures. The formula
installs the prebuilt binary, and the third-party license notices the
tarball carries beside it into the formula's doc directory (issue #682;
scripts/check_notices.py fails if that line goes).

The release workflow's host job attaches the formula to the GitHub
Release as crabcrop.rb, and its publish-homebrew-tap job
(scripts/publish_homebrew_tap.py) then puts that file in the tap, the
repository crabcrop/homebrew-tap, as Formula/crabcrop.rb (issue #894).
Homebrew installs a formula from a tap only, never from a file or a URL,
so the tap is what `brew install crabcrop/tap/crabcrop` reads, and the
formula has to pass the checks a tap runs: `brew style` and
`brew audit --strict`. See RELEASING.md.

A sha256.sum that cannot be read, that lists a file name twice or that
lacks one of the four tarballs gets no formula: one line on stderr and
exit status 1.
"""
import re
import sys

BASE = "https://github.com/dayvson/crabcrop/releases/download/v{version}"

# The part of the formula that is the same for every release. A raw
# string, so Ruby's `#{...}` needs no escaping from Python. The test
# starts the server and asks it for /health, because `--version`
# alone shows only that the binary loads. The caveat and the test
# name what the server reads (docs/configuration.md), and
# scripts/test_release_formula.py holds them to it.
FORMULA_BODY = r'''
  def install
    bin.install "crabcrop"
    doc.install "THIRD-PARTY-NOTICES.md"
  end

  def caveats
    <<~EOS
      crabcrop takes its configuration from the environment and will not start
      without CRABCROP_SECRET (at least 16 bytes), for example:
        export CRABCROP_SECRET="$(openssl rand -hex 32)"
    EOS
  end

  test do
    require "securerandom"

    assert_match version.to_s, shell_output("#{bin}/crabcrop --version")

    port = free_port
    ENV["CRABCROP_SECRET"] = SecureRandom.hex(32)
    ENV["CRABCROP_BIND"] = "127.0.0.1"
    ENV["PORT"] = port.to_s
    pid = spawn bin/"crabcrop"
    begin
      10.times do
        break if quiet_system bin/"crabcrop", "health"

        sleep 1
      end
      assert_equal "ok", shell_output("#{bin}/crabcrop health").strip
    ensure
      Process.kill("TERM", pid)
      Process.wait(pid)
    end
  end
end
'''


class Refusal(Exception):
    """A reason to print no formula."""


def read_sums(sums_path):
    """The digest sha256.sum gives each file name."""
    try:
        with open(sums_path, encoding="utf-8") as sums_file:
            lines = sums_file.read().splitlines()
    except (OSError, UnicodeDecodeError) as err:
        raise Refusal(f"cannot read {sums_path}: {err}") from err
    sums = {}
    for line in lines:
        parts = line.split()
        if len(parts) != 2:
            continue
        # sha256sum writes `*` before a file it read in binary mode.
        name = parts[1].lstrip("*")
        # Two lines for one file leave no way to tell which digest
        # the release's tarball has, so neither is taken.
        if name in sums:
            raise Refusal(f"{name} is listed twice in {sums_path}")
        sums[name] = parts[0]
    return sums


def formula(version, sums, sums_path="sha256.sum"):
    """The formula for release `version`, whose files have the digests in `sums`."""
    # The version and the digests are interpolated into quoted
    # Ruby strings in the generated formula, so validate both
    # before they can break out of a string literal (audit
    # R2-42). The version rule matches bump_version.py.
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise Refusal(f"version is not strict semver (X.Y.Z): {version!r}")

    def sha(target):
        name = f"crabcrop-{target}.tar.xz"
        if name not in sums:
            raise Refusal(f"{name} not in {sums_path}")
        digest = sums[name]
        if not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise Refusal(f"digest for {name} is not 64 hex characters: {digest!r}")
        return name, digest

    def block(target, indent="    "):
        name, digest = sha(target)
        url = f"{BASE.format(version=version)}/{name}"
        return f'{indent}url "{url}"\n{indent}sha256 "{digest}"'

    # No `version` line: Homebrew reads the version from the /vX.Y.Z/
    # every URL carries, and `brew audit --strict` calls a line that
    # repeats it redundant. The `livecheck` block follows the release
    # GitHub marks as latest, which is never a prerelease: without it
    # Homebrew reads the tags, and a tag exists before its release
    # does. Reading the tags, Homebrew leaves out one spelled alpha,
    # beta, rc and the like, so v0.18.0-rc.1 would not count as the
    # newest version; a prerelease spelled another way would.
    head = f'''class Crabcrop < Formula
  desc "On-demand image optimization service"
  homepage "https://crabcrop.org"
  license "MIT"

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    on_arm do
{block("aarch64-apple-darwin", "      ")}
    end
    on_intel do
{block("x86_64-apple-darwin", "      ")}
    end
  end

  on_linux do
    on_arm do
{block("aarch64-unknown-linux-gnu", "      ")}
    end
    on_intel do
{block("x86_64-unknown-linux-gnu", "      ")}
    end
  end
'''
    return head + FORMULA_BODY


def main(argv=None):
    args = sys.argv[1:] if argv is None else argv
    if len(args) != 2:
        raise SystemExit("usage: release_formula.py X.Y.Z sha256.sum")
    version, sums_path = args
    try:
        text = formula(version, read_sums(sums_path), sums_path)
    except Refusal as err:
        raise SystemExit(str(err))
    # write, not print: the file ends in one newline, and `brew style`
    # refuses the second one print would add (Layout/TrailingEmptyLines).
    sys.stdout.write(text)


if __name__ == "__main__":
    main()
