#!/usr/bin/env python3
"""Tests for scripts/release_formula.py.

Each case runs the script the way the release's host job does, with a
version and a sha256.sum, and reads what it printed. The formula for a
sample sha256.sum is compared with the whole text, which is the text
that passed Homebrew's own checks with a release's version and digests
in it (`brew style`, `brew audit --strict`, `brew readall` for every
system, and `brew test`; issue #894). A change to the formula changes
that text here too, and needs those checks again: the tap's workflow
runs them. The other cases are the inputs that get no formula: a
sha256.sum that cannot be read, lists a file twice or lacks a tarball,
a digest or a version of the wrong shape. Run directly:
python3 scripts/test_release_formula.py
"""
import importlib.util
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
SCRIPT = HERE / "release_formula.py"
SPEC = importlib.util.spec_from_file_location("release_formula", SCRIPT)
rf = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rf)

RUBY = shutil.which("ruby")
USAGE = "usage: release_formula.py X.Y.Z sha256.sum"
DIGESTS = {
    "aarch64-apple-darwin": "a1" * 32,
    "aarch64-unknown-linux-gnu": "b2" * 32,
    "x86_64-apple-darwin": "c3" * 32,
    "x86_64-unknown-linux-gnu": "d4" * 32,
}


def sums(digests=None):
    """A sha256.sum as cargo-dist writes it: a `*` before each name, the
    source tarball after the four binaries, and a blank last line."""
    lines = [f"{digest} *crabcrop-{target}.tar.xz" for target, digest in (DIGESTS if digests is None else digests).items()]
    return "\n".join([*lines, f"{'e5' * 32} *source.tar.gz", ""]) + "\n"


EXPECTED = r'''class Crabcrop < Formula
  desc "On-demand image optimization service"
  homepage "https://crabcrop.org"
  license "MIT"

  livecheck do
    url :stable
    strategy :github_latest
  end

  on_macos do
    on_arm do
      url "https://github.com/dayvson/crabcrop/releases/download/v1.2.3/crabcrop-aarch64-apple-darwin.tar.xz"
      sha256 "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1"
    end
    on_intel do
      url "https://github.com/dayvson/crabcrop/releases/download/v1.2.3/crabcrop-x86_64-apple-darwin.tar.xz"
      sha256 "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/dayvson/crabcrop/releases/download/v1.2.3/crabcrop-aarch64-unknown-linux-gnu.tar.xz"
      sha256 "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2"
    end
    on_intel do
      url "https://github.com/dayvson/crabcrop/releases/download/v1.2.3/crabcrop-x86_64-unknown-linux-gnu.tar.xz"
      sha256 "d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4"
    end
  end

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


class ReleaseFormula(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.sums = Path(self.tmp.name) / "sha256.sum"

    def tearDown(self):
        self.tmp.cleanup()

    def run_script(self, *args):
        return subprocess.run([sys.executable, str(SCRIPT), *args], capture_output=True, text=True)

    def generate(self, text=None, version="1.2.3"):
        """Run the script on a sha256.sum holding `text`, the sample when None."""
        self.sums.write_text(sums() if text is None else text, encoding="utf-8")
        return self.run_script(version, str(self.sums))

    def formula(self, text=None):
        done = self.generate(text)
        self.assertEqual((done.returncode, done.stderr), (0, ""))
        return done.stdout

    def assert_refused(self, done, message):
        """One line on stderr, exit status 1, and nothing on stdout, which
        the release job redirects into crabcrop.rb."""
        self.assertEqual((done.returncode, done.stdout, done.stderr), (1, "", message + "\n"))

    def test_the_formula_for_a_release(self):
        self.assertEqual(self.formula(), EXPECTED)

    def test_the_file_ends_in_one_newline(self):
        # `brew style` refuses a blank last line (Layout/TrailingEmptyLines),
        # which the formula had until issue #894.
        text = self.formula()
        self.assertTrue(text.endswith("\nend\n"), repr(text[-12:]))

    def test_there_is_no_version_line(self):
        # `brew audit --strict` calls it redundant with the version the
        # URLs carry; the test block's `version.to_s` reads that one.
        self.assertIsNone(re.search(r"(?m)^\s*version\b", self.formula()))

    def test_livecheck_follows_the_latest_release(self):
        text = self.formula()
        block = "  livecheck do\n    url :stable\n    strategy :github_latest\n  end\n"
        self.assertIn(block, text)
        # `brew style` wants the block after `license` and before the
        # first `on_macos`.
        self.assertLess(text.index('  license "MIT"\n'), text.index(block))
        self.assertLess(text.index(block), text.index("  on_macos do\n"))

    def test_each_system_gets_its_own_tarball(self):
        found = {}
        for system, body in re.findall(r"(?ms)^  on_(macos|linux) do\n(.*?)^  end$", self.formula()):
            for cpu, url, digest in re.findall(r'(?m)^    on_(arm|intel) do\n      url "(.*)"\n      sha256 "(.*)"\n    end$', body):
                found[system, cpu] = (url, digest)
        base = "https://github.com/dayvson/crabcrop/releases/download/v1.2.3"
        expected = {
            ("macos", "arm"): "aarch64-apple-darwin",
            ("macos", "intel"): "x86_64-apple-darwin",
            ("linux", "arm"): "aarch64-unknown-linux-gnu",
            ("linux", "intel"): "x86_64-unknown-linux-gnu",
        }
        self.assertEqual(
            found, {key: (f"{base}/crabcrop-{target}.tar.xz", DIGESTS[target]) for key, target in expected.items()}
        )

    def test_the_binary_and_the_notices_are_installed(self):
        self.assertIn('  def install\n    bin.install "crabcrop"\n    doc.install "THIRD-PARTY-NOTICES.md"\n  end\n', self.formula())

    def test_only_the_four_tarballs_are_read(self):
        # sha256sum's text mode (two spaces, no `*`), no source tarball,
        # no blank line, another order, and files the formula does not
        # install: the formula is the same.
        lines = [f"{digest}  crabcrop-{target}.tar.xz\n" for target, digest in reversed(DIGESTS.items())]
        lines += [f"{'f6' * 32}  crabcrop-installer.sh\n", "not a checksum line at all\n"]
        self.assertEqual(self.formula("".join(lines)), EXPECTED)

    @unittest.skipUnless(RUBY, "no ruby on PATH")
    def test_the_formula_is_ruby(self):
        formula = Path(self.tmp.name) / "crabcrop.rb"
        formula.write_text(self.formula(), encoding="utf-8")
        done = subprocess.run([RUBY, "-c", str(formula)], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_the_caveat_and_the_test_name_what_the_server_reads(self):
        # A release takes no new assets once it is published, so a
        # formula that names a length or a variable the server has
        # moved away from stays on that release as it is.
        text = self.formula()
        least = re.search(r"(?m)^const MIN_SECRET_BYTES: usize = (\d+);$", (ROOT / "src/config.rs").read_text(encoding="utf-8"))
        self.assertIsNotNone(least, "src/config.rs no longer declares MIN_SECRET_BYTES, the least length the caveat names")
        self.assertIn(f"without CRABCROP_SECRET (at least {least.group(1)} bytes)", text)
        documented = set(re.findall(r"(?m)^\| `([A-Z_]+)` \|", (ROOT / "docs/configuration.md").read_text(encoding="utf-8")))
        named = set(re.findall(r'ENV\["([A-Z_]+)"\]', text))
        self.assertEqual(named, {"CRABCROP_SECRET", "CRABCROP_BIND", "PORT"})
        self.assertEqual(named - documented, set(), "the formula's test sets a variable docs/configuration.md does not list")

    def test_a_missing_sums_file_is_refused(self):
        done = self.run_script("1.2.3", str(self.sums))
        self.assert_refused(done, f"cannot read {self.sums}: [Errno 2] No such file or directory: '{self.sums}'")

    def test_a_sums_file_that_cannot_be_read_is_refused(self):
        # Never a traceback: the release job's log shows this line.
        done = self.run_script("1.2.3", self.tmp.name)
        self.assertEqual((done.returncode, done.stdout), (1, ""))
        self.assertRegex(done.stderr, rf"\Acannot read {re.escape(self.tmp.name)}: .*\n\Z")
        self.sums.write_bytes(b"\xff\xfe" + sums().encode())
        done = self.run_script("1.2.3", str(self.sums))
        self.assertEqual((done.returncode, done.stdout), (1, ""))
        self.assertRegex(done.stderr, rf"\Acannot read {re.escape(str(self.sums))}: .*\n\Z")

    def test_a_file_listed_twice_is_refused(self):
        name = "crabcrop-x86_64-apple-darwin.tar.xz"
        cases = {
            "another digest": f"{'f6' * 32} *{name}\n",
            "the same digest": f"{DIGESTS['x86_64-apple-darwin']} *{name}\n",
            "without the binary marker": f"{'f6' * 32}  {name}\n",
        }
        for case, line in cases.items():
            with self.subTest(case=case):
                # Before this was refused, the last line's digest went
                # into the formula.
                self.assert_refused(self.generate(sums() + line), f"{name} is listed twice in {self.sums}")
        with self.subTest(case="a file the formula does not install"):
            self.assert_refused(self.generate(sums() + f"{'f6' * 32} *source.tar.gz\n"), f"source.tar.gz is listed twice in {self.sums}")

    def test_a_missing_tarball_is_refused(self):
        for target in DIGESTS:
            with self.subTest(target=target):
                rest = {name: digest for name, digest in DIGESTS.items() if name != target}
                self.assert_refused(self.generate(sums(rest)), f"crabcrop-{target}.tar.xz not in {self.sums}")
        with self.subTest(target="all of them"):
            self.assert_refused(self.generate(""), f"crabcrop-aarch64-apple-darwin.tar.xz not in {self.sums}")

    def test_a_digest_of_the_wrong_shape_is_refused(self):
        name = "crabcrop-aarch64-unknown-linux-gnu.tar.xz"
        for digest in ("B2" * 32, "b2" * 31, "b2" * 33, '"' + "b2" * 31 + '"', "#{bin}"):
            with self.subTest(digest=digest):
                done = self.generate(sums({**DIGESTS, "aarch64-unknown-linux-gnu": digest}))
                self.assert_refused(done, f"digest for {name} is not 64 hex characters: {digest!r}")

    def test_a_version_of_the_wrong_shape_is_refused(self):
        # A prerelease gets no formula: the host job does not run the
        # script for one, and the script would not take its version.
        for version in ("1.2", "1.2.3.4", "v1.2.3", "1.2.3-rc.1", "1.2.3+build-7", '1.2.3"', "1.2.3\n", ""):
            with self.subTest(version=version):
                self.assert_refused(self.generate(version=version), f"version is not strict semver (X.Y.Z): {version!r}")

    def test_wrong_arguments_print_the_usage(self):
        self.sums.write_text(sums(), encoding="utf-8")
        for args in ([], ["1.2.3"], ["1.2.3", str(self.sums), "crabcrop.rb"]):
            with self.subTest(args=args):
                self.assert_refused(self.run_script(*args), USAGE)

    def test_the_functions_refuse_with_an_exception(self):
        # What a script that imports this one catches; only the command
        # line turns it into an exit status.
        self.sums.write_text(sums(), encoding="utf-8")
        self.assertEqual(rf.formula("1.2.3", rf.read_sums(self.sums), self.sums), EXPECTED)
        with self.assertRaises(rf.Refusal) as caught:
            rf.read_sums(Path(self.tmp.name) / "absent.sum")
        self.assertIn("cannot read", str(caught.exception))
        with self.assertRaises(rf.Refusal) as caught:
            rf.formula("1.2.3", {}, "the release's sha256.sum")
        self.assertEqual(str(caught.exception), "crabcrop-aarch64-apple-darwin.tar.xz not in the release's sha256.sum")


if __name__ == "__main__":
    unittest.main()
