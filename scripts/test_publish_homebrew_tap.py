#!/usr/bin/env python3
"""Tests for scripts/publish_homebrew_tap.py.

A fake GitHub answers every request the script makes: the release's
crabcrop.rb and sha256.sum as github.com serves them, and the tap
repository and its formula file as api.github.com's contents API does,
with the blob SHA a write must name and the 409 and 422 it gives a
write that names the wrong one or none. The release's formula is the
one scripts/release_formula.py prints. Each case asserts the requests
the release job would make (issue #894): a prerelease, a formula that
does not describe the release, a tap that already has the file, a tap
at a newer release and a tap GitHub will not show write nothing. Every
run, whatever its case, also asserts that the token is in nothing
printed and went only to api.github.com, in the Authorization header.
The last cases send real requests to a server on this machine, one of
them the whole job's, with the fake GitHub behind that server; some get
an answer that ends early, or none at all. Run directly:
python3 scripts/test_publish_homebrew_tap.py
"""
import base64
import contextlib
import hashlib
import http.server
import importlib.util
import io
import json
import os
import re
import socket
import sys
import threading
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
# The script imports scripts/release_formula.py by name.
sys.path.insert(0, str(HERE))


def load(name):
    spec = importlib.util.spec_from_file_location(name, HERE / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


pt = load("publish_homebrew_tap")
rf = load("release_formula")

# The script turns a failure into a GitHub annotation under Actions; the
# cases read the plain message instead, and CI shows no error for them.
os.environ.pop("GITHUB_ACTIONS", None)

TAP = "crabcrop/homebrew-tap"
PATH = "Formula/crabcrop.rb"
DOWNLOADS = "https://github.com/dayvson/crabcrop/releases/download"
REPOSITORY = f"https://api.github.com/repos/{TAP}"
CONTENTS = f"{REPOSITORY}/contents/{PATH}"
# Made up, in the shape of a fine-grained token.
SECRET = "11QK7ZW3A0vRtYp5mXc2Ld_h8NfGs4JbUe9"
TOKEN = f"github_pat_{SECRET}"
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
    return ("\n".join([*lines, f"{'e5' * 32} *source.tar.gz", ""]) + "\n").encode()


def formula(version="1.2.3", **digests):
    """The crabcrop.rb the host job generates for `version`, with `digests` in place of the sample's."""
    listed = {f"crabcrop-{target}.tar.xz": digest for target, digest in {**DIGESTS, **digests}.items()}
    return rf.formula(version, listed).encode()


def blob_sha(data):
    """The SHA git gives a file's content, which the contents API names a file by."""
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def answer(status, **fields):
    return status, json.dumps(fields).encode()


class GitHub:
    """A release's files on github.com, and the tap behind api.github.com."""

    def __init__(self, tap=None, release=None, version="1.2.3", repository=200, read=None, write=None, stores=None, lag=0):
        self.files = f"{DOWNLOADS}/v{version}/"
        self.release = {"crabcrop.rb": formula(version), "sha256.sum": sums()} if release is None else release
        # The tap's file, None while it has none, and what a write
        # leaves there: `stores` turns the bytes sent into the bytes
        # kept, and the first `lag` reads after a write show the file
        # as it was before.
        self.tap, self.stores, self.lag = tap, stores, lag
        self.repository, self.read, self.write = repository, read, write
        self.requests, self.writes, self.before = [], [], []

    def request(self, method, url, headers=None, body=None):
        headers = dict(headers or {})
        self.requests.append((method, url, headers, body))
        if url.startswith(self.files) and method == "GET":
            name = url[len(self.files) :]
            return (200, self.release[name]) if name in self.release else (404, b"Not Found")
        if headers.get("Authorization") != f"Bearer {TOKEN}":
            return answer(401, message="Bad credentials")
        if (method, url) == ("GET", REPOSITORY):
            if self.repository != 200:
                return answer(self.repository, message={401: "Bad credentials", 404: "Not Found"}.get(self.repository, "Forbidden"))
            return answer(200, full_name=TAP, default_branch="main")
        if (method, url) == ("GET", CONTENTS):
            if self.read is not None:
                return answer(self.read, message="Server Error")
            shown = self.before.pop(0) if self.before else self.tap
            if shown is None:
                return answer(404, message="Not Found")
            # GitHub breaks the content into lines, as encodebytes does.
            return answer(200, type="file", encoding="base64", path=PATH, sha=blob_sha(shown), content=base64.encodebytes(shown).decode())
        if (method, url) == ("PUT", CONTENTS):
            payload = json.loads(body)
            self.writes.append(payload)
            if self.write is not None:
                return answer(self.write, message="Server Error")
            if self.tap is not None and "sha" not in payload:
                return answer(422, message='Invalid request.\n\n"sha" wasn\'t supplied.')
            if payload.get("sha") != (blob_sha(self.tap) if self.tap is not None else None):
                return answer(409, message=f"{PATH} does not match {payload.get('sha')}")
            created, sent = self.tap is None, base64.b64decode(payload["content"])
            self.before = [self.tap] * self.lag
            self.tap = self.stores(sent) if self.stores else sent
            return answer(201 if created else 200, content={"path": PATH})
        raise AssertionError(f"unexpected request {method} {url}")

    def api(self):
        """The requests to api.github.com, as `METHOD url`."""
        return [f"{method} {url}" for method, url, _, _ in self.requests if url.startswith("https://api.github.com/")]

    def downloads(self):
        return [url for _, url, _, _ in self.requests if not url.startswith("https://api.github.com/")]


class PublishHomebrewTap(unittest.TestCase):
    def setUp(self):
        self.slept = []

    def run_job(self, github, tag="v1.2.3", token=TOKEN, wait="0", args=(), actions=False):
        """(exit code, progress lines, stderr) of one run against `github`."""
        lines, err, printed = [], io.StringIO(), io.StringIO()
        env = {"HOMEBREW_TAP_TOKEN": token} if token is not None else {}
        if actions:
            env["GITHUB_ACTIONS"] = "true"
        with mock.patch.dict(os.environ, env), contextlib.redirect_stderr(err), contextlib.redirect_stdout(printed):
            if token is None:
                os.environ.pop("HOMEBREW_TAP_TOKEN", None)
            code = pt.main(["--tag", tag, "--wait", wait, *args], request=github.request, sleep=self.slept.append, out=lines.append)
        self.stdout = printed.getvalue()
        self.assert_the_token_is_kept(github, [*lines, err.getvalue(), self.stdout])
        if code == 1 and not actions:
            # One line, never a traceback.
            self.assertRegex(err.getvalue(), r"\Apublish_homebrew_tap\.py: [^\n]+\n\Z")
        return code, lines, err.getvalue()

    def assert_the_token_is_kept(self, github, printed):
        """No part of the token in anything printed, and the token in the
        Authorization header of the requests to api.github.com alone."""
        pieces = [SECRET[at : at + 8] for at in range(len(SECRET) - 7)]
        for text in printed:
            self.assertEqual([piece for piece in pieces if piece in text], [], f"part of the token was printed: {text!r}")
        for method, url, headers, body in github.requests:
            carriers = [name for name, value in headers.items() if any(piece in str(value) for piece in pieces)]
            if url.startswith("https://api.github.com/"):
                self.assertEqual(carriers, ["Authorization"], f"{method} {url}")
            else:
                self.assertEqual((carriers, "Authorization" in headers), ([], False), f"the token left for {url}")
            self.assertFalse(any(piece in url for piece in pieces), "the token is in a URL")
            self.assertFalse(any(piece.encode() in (body or b"") for piece in pieces), "the token is in a request body")

    def test_a_tap_at_an_older_release_gets_one_write_naming_its_blob(self):
        old = formula("1.2.2")
        github = GitHub(tap=old)
        code, lines, err = self.run_job(github)
        self.assertEqual(code, 0, err)
        self.assertEqual(github.downloads(), [f"{DOWNLOADS}/v1.2.3/crabcrop.rb", f"{DOWNLOADS}/v1.2.3/sha256.sum"])
        # The repository, the file, the write, and the file read back.
        self.assertEqual(github.api(), [f"GET {REPOSITORY}", f"GET {CONTENTS}", f"PUT {CONTENTS}", f"GET {CONTENTS}"])
        (write,) = github.writes
        self.assertEqual(sorted(write), ["content", "message", "sha"])
        self.assertEqual(write["message"], "crabcrop 1.2.3")
        self.assertEqual(write["sha"], blob_sha(old))
        # The bytes the release carries, and nothing else.
        self.assertEqual(base64.b64decode(write["content"]), formula())
        self.assertEqual(github.tap, formula())
        self.assertIn(f"putting the crabcrop.rb of release v1.2.3 in {TAP} as {PATH}, in place of 1.2.2", lines)
        self.assertIn(f"{TAP} has crabcrop 1.2.3 as {PATH}", lines)

    def test_a_tap_without_the_file_gets_it_as_a_new_file(self):
        github = GitHub(tap=None)
        code, lines, err = self.run_job(github)
        self.assertEqual(code, 0, err)
        (write,) = github.writes
        self.assertEqual(sorted(write), ["content", "message"], "a new file names no blob")
        self.assertEqual(github.tap, formula())
        self.assertIn(f"putting the crabcrop.rb of release v1.2.3 in {TAP} as {PATH}, a new file", lines)

    def test_a_tap_that_has_the_releases_bytes_is_left_alone(self):
        github = GitHub(tap=formula())
        code, lines, err = self.run_job(github)
        self.assertEqual(code, 0, err)
        self.assertEqual(github.writes, [])
        self.assertEqual(github.api(), [f"GET {REPOSITORY}", f"GET {CONTENTS}"])
        self.assertIn(f"{TAP} already has the crabcrop.rb of release v1.2.3 as {PATH}; nothing to publish", lines)

    def test_a_rerun_writes_nothing_twice(self):
        github = GitHub(tap=formula("1.2.2"))
        for attempt in (1, 2):
            code, _, err = self.run_job(github)
            self.assertEqual(code, 0, err)
            self.assertEqual(len(github.writes), 1, f"attempt {attempt}")

    def test_a_tap_at_a_newer_release_is_never_moved_back(self):
        # 1.10.0 is newer than 1.2.3 by its numbers, and older by its letters.
        for tap, release in (("1.2.4", "1.2.3"), ("1.3.0", "1.2.3"), ("2.0.0", "1.2.3"), ("1.10.0", "1.2.3")):
            with self.subTest(tap=tap, release=release):
                newer = formula(tap)
                github = GitHub(tap=newer)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"{TAP} has {PATH} at {tap}, a newer release than {release}: the tap never moves back", err)
                self.assertEqual((github.writes, github.tap), ([], newer))

    def test_versions_compare_by_number(self):
        self.assertGreater(pt.numeric("1.10.0"), pt.numeric("1.9.0"))
        self.assertGreater(pt.numeric("1.2.10"), pt.numeric("1.2.9"))
        self.assertEqual(pt.numeric("01.2.3"), (1, 2, 3))
        # The last is 1.2.3 in Arabic-Indic digits, which int() would read.
        for version in ("1.2", "1.2.3.4", "1.2.3-rc.1", "1.2.3+build-7", "v1.2.3", "", "\u0661.\u0662.\u0663"):
            with self.subTest(version=version.encode("unicode_escape")):
                self.assertIsNone(pt.numeric(version))
        # A tap behind by its numbers, though ahead by its letters, is replaced.
        github = GitHub(tap=formula("1.2.3"), version="1.10.0")
        code, lines, err = self.run_job(github, tag="v1.10.0")
        self.assertEqual(code, 0, err)
        self.assertEqual(github.tap, formula("1.10.0"))
        self.assertIn(f"putting the crabcrop.rb of release v1.10.0 in {TAP} as {PATH}, in place of 1.2.3", lines)

    def test_the_same_release_with_other_bytes_is_left_as_it_is(self):
        # Changed in the tap by hand: the job says so and replaces nothing.
        edited = formula().replace(b"On-demand image optimization service", b"Image optimization service")
        github = GitHub(tap=edited)
        code, _, err = self.run_job(github)
        self.assertEqual(code, 1)
        self.assertIn(f"{TAP} has {PATH} at 1.2.3 already, but not with the bytes release v1.2.3 carries", err)
        self.assertIn("this job does not replace it (RELEASING.md, pipeline step 4)", err)
        self.assertEqual((github.writes, github.tap), ([], edited))

    def test_a_formula_from_before_the_tap_is_read_by_its_version(self):
        # Until issue #894 the formula stated its version and ended in a
        # blank line; a tap that was given one is still an older release.
        old = formula("1.2.2").replace(b'  license "MIT"\n', b'  license "MIT"\n  version "1.2.2"\n') + b"\n"
        self.assertEqual(pt.formula_version(old.decode()), (1, 2, 2))
        github = GitHub(tap=old)
        code, _, err = self.run_job(github)
        self.assertEqual(code, 0, err)
        self.assertEqual(github.writes[0]["sha"], blob_sha(old))

    def test_a_tap_file_of_no_one_release_is_not_replaced(self):
        mixed = formula("1.2.2").replace(b"/v1.2.2/crabcrop-x86_64-apple-darwin", b"/v1.2.4/crabcrop-x86_64-apple-darwin")
        stated = formula("1.2.2").replace(b'  license "MIT"\n', b'  license "MIT"\n  version "1.2.4"\n')
        for case, held in (("no url", b"class Crabcrop < Formula\nend\n"), ("two releases", mixed), ("a version its urls do not have", stated)):
            with self.subTest(case=case):
                github = GitHub(tap=held)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"cannot tell which release {PATH} in {TAP} is for", err)
                self.assertEqual((github.writes, github.tap), ([], held))

    def test_a_prerelease_is_skipped_before_anything_is_read(self):
        for token in (TOKEN, None):
            with self.subTest(token=token is not None):
                github = GitHub()
                code, lines, err = self.run_job(github, tag="v1.2.3-rc.1", token=token)
                self.assertEqual(code, 0, err)
                self.assertEqual(github.requests, [])
                self.assertIn("1.2.3-rc.1 is a prerelease: not putting it in the tap, where it would become the version brew installs", lines)

    def test_prereleases_follow_the_npm_dist_tag_rule(self):
        for version, prerelease in (("1.2.3", False), ("1.2.3-rc.1", True), ("1.2.3-beta.2+sha.5", True), ("1.2.3+build-7", False)):
            with self.subTest(version=version):
                self.assertEqual(pt.is_prerelease(version), prerelease)

    def test_a_version_with_build_metadata_has_no_formula_to_publish(self):
        # The host job makes a formula for X.Y.Z alone.
        github = GitHub()
        code, lines, err = self.run_job(github, tag="v1.2.3+build-7")
        self.assertEqual(code, 0, err)
        self.assertEqual(github.requests, [])
        self.assertIn("1.2.3+build-7 carries build metadata: its release has no formula, so nothing goes to the tap", lines)

    def test_a_formula_that_does_not_describe_the_release_is_refused_before_the_tap_is_read(self):
        base = f"{DOWNLOADS}/v1.2.3"
        linux_arm = (
            f'      url "{base}/crabcrop-aarch64-unknown-linux-gnu.tar.xz"\n      sha256 "{DIGESTS["aarch64-unknown-linux-gnu"]}"\n'
        ).encode()
        intel_mac_digest = f'      sha256 "{DIGESTS["x86_64-apple-darwin"]}"\n'.encode()
        self.assertEqual((formula().count(linux_arm), formula().count(intel_mac_digest)), (1, 1))
        fifth = f'      url "{base}/crabcrop-riscv64gc-unknown-linux-gnu.tar.xz"\n      sha256 "{"f6" * 32}"\n'.encode()
        cases = {
            "another version": (
                formula("1.2.2"),
                f"{DOWNLOADS}/v1.2.2/crabcrop-aarch64-apple-darwin.tar.xz is not one of the four tarballs of v1.2.3",
            ),
            "a wrong digest": (
                formula(**{"x86_64-apple-darwin": "f6" * 32}),
                f"its sha256 for crabcrop-x86_64-apple-darwin.tar.xz is {'f6' * 32}, and the release's sha256.sum has {'c3' * 32}",
            ),
            "a missing target": (formula().replace(linux_arm, b""), "it has no url for crabcrop-aarch64-unknown-linux-gnu.tar.xz"),
            "an extra url": (
                formula().replace(linux_arm, linux_arm + fifth),
                f"{base}/crabcrop-riscv64gc-unknown-linux-gnu.tar.xz is not one of the four tarballs of v1.2.3",
            ),
            "an extra url on another host": (
                formula().replace(linux_arm, linux_arm + b'      url "https://downloads.example/crabcrop-x86_64-apple-darwin.tar.xz"\n'),
                "https://downloads.example/crabcrop-x86_64-apple-darwin.tar.xz is not one of the four tarballs of v1.2.3",
            ),
            "a tarball with two urls": (formula().replace(linux_arm, linux_arm * 2), "crabcrop-aarch64-unknown-linux-gnu.tar.xz has two url lines"),
            "a url in another form": (formula().replace(b'      url "', b"      url('", 1), "line 13 is a url line of another form than `url \"...\"`"),
            "a url with no digest": (formula().replace(intel_mac_digest, b""), "no sha256 follows the url for crabcrop-x86_64-apple-darwin.tar.xz"),
            "a digest with no url": (formula().replace(intel_mac_digest, intel_mac_digest * 2), "line 19 gives a sha256 to no url"),
            "not a formula": (b"<html>Not Found</html>\n", "it has no url for crabcrop-aarch64-apple-darwin.tar.xz"),
        }
        # The eight url and sha256 lines are all there, and the file is
        # still not the one the host job generated: cut short, as a
        # download can arrive, or with a line the generator does not
        # print. Each case names the first line that differs.
        whole = formula()
        after_the_digests = whole.rindex(b'sha256 "') + len(b'sha256 "') + 64 + len(b'"\n')
        for case, (served, line) in {
            "cut short after its last sha256": (whole[:after_the_digests], 30),
            "cut short in its last line": (whole[:-2], 68),
            "a line more": (whole.replace(b'  license "MIT"\n', b'  license "MIT"\n  revision 1\n'), 5),
            "another line end": (whole.replace(b"\n", b"\r\n"), 1),
            "a byte that is no UTF-8": (whole.replace(b"crabcrop takes", b"crabcrop\xff takes"), 40),
        }.items():
            cases[case] = (
                served,
                f"from line {line} on it is not the formula scripts/release_formula.py prints for v1.2.3 with those digests "
                f"({len(served.decode(errors='replace'))} characters, where that formula has {len(whole)})",
            )
        self.assertEqual(pt.formula_problems(whole.decode(), sums().decode(), "1.2.3"), [])
        for case, (served, problem) in cases.items():
            with self.subTest(case=case):
                github = GitHub(tap=formula("1.2.2"), release={"crabcrop.rb": served, "sha256.sum": sums()})
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn("the crabcrop.rb of release v1.2.3 does not describe that release, so the tap is left as it is: ", err)
                self.assertIn(problem, err)
                self.assertEqual((github.api(), github.writes), ([], []), "the tap was read before the formula was checked")

    def test_the_digests_are_the_ones_the_release_lists(self):
        one = "crabcrop-x86_64-unknown-linux-gnu.tar.xz"
        without = {target: digest for target, digest in DIGESTS.items() if target != "x86_64-unknown-linux-gnu"}
        cases = {
            "a tarball sha256.sum does not list": sums(without),
            "a tarball sha256.sum lists twice": sums() + f"{DIGESTS['x86_64-unknown-linux-gnu']} *{one}\n".encode(),
            "a digest of the wrong shape": sums({**DIGESTS, "x86_64-unknown-linux-gnu": "D4" * 32}),
        }
        for case, listed in cases.items():
            with self.subTest(case=case):
                github = GitHub(release={"crabcrop.rb": formula(), "sha256.sum": listed})
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"the release's sha256.sum gives no one sha256 for {one}", err)
                self.assertEqual(github.api(), [])
        # sha256sum's text mode, another order, and files the formula
        # does not install change nothing.
        lines = [f"{digest}  crabcrop-{target}.tar.xz\n" for target, digest in reversed(DIGESTS.items())]
        text = "".join([*lines, f"{'f6' * 32}  crabcrop-installer.sh\n", "not a checksum line at all\n"])
        self.assertEqual(pt.formula_problems(formula().decode(), text, "1.2.3"), [])

    def test_the_generator_prints_a_formula_the_check_takes(self):
        self.assertEqual(pt.formula_problems(formula().decode(), sums().decode(), "1.2.3"), [])
        self.assertEqual(rf.BASE, pt.RELEASES + "/v{version}")
        self.assertEqual(pt.formula_version(formula().decode()), (1, 2, 3))
        # A version the generator prints no formula for is a problem, not
        # an exception: the job never asks for one, and a caller might.
        candidate = formula().decode().replace("/v1.2.3/", "/v1.2.3-rc.1/")
        (problem,) = pt.formula_problems(candidate, sums().decode(), "1.2.3-rc.1")
        self.assertEqual(
            problem, "scripts/release_formula.py prints no formula for that release (version is not strict semver (X.Y.Z): '1.2.3-rc.1')"
        )

    def test_the_targets_are_the_ones_dist_builds(self):
        listed = re.search(r"(?m)^targets = \[(.*)\]$", (ROOT / "dist-workspace.toml").read_text(encoding="utf-8"))
        self.assertIsNotNone(listed, "dist-workspace.toml no longer lists its targets on one line")
        self.assertEqual(sorted(re.findall(r'"([^"]+)"', listed.group(1))), sorted(pt.TARGETS))

    def test_a_release_without_a_formula_is_refused(self):
        for missing in ("crabcrop.rb", "sha256.sum"):
            with self.subTest(missing=missing):
                release = {"crabcrop.rb": formula(), "sha256.sum": sums()}
                del release[missing]
                github = GitHub(tap=formula("1.2.2"), release=release)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"{DOWNLOADS}/v1.2.3/{missing} answered 404: the release v1.2.3 is not published or carries no {missing}", err)
                self.assertEqual((github.api(), github.writes), ([], []))

    def test_a_download_that_fails_is_refused(self):
        github = GitHub()
        github.request = lambda method, url, headers=None, body=None: (503, b"")
        code, _, err = self.run_job(github)
        self.assertEqual(code, 1)
        self.assertIn(f"{DOWNLOADS}/v1.2.3/crabcrop.rb answered 503, so the release's crabcrop.rb could not be read", err)

    def test_without_the_token_nothing_is_read(self):
        for token in (None, "", " \n"):
            with self.subTest(token=token):
                github = GitHub(tap=formula("1.2.2"))
                code, _, err = self.run_job(github, token=token)
                self.assertEqual(code, 1)
                self.assertIn(f"HOMEBREW_TAP_TOKEN is not set, so nothing can be written to {TAP}: add it, a fine-grained GitHub token", err)
                self.assertIn("whose resource owner is crabcrop, limited to the homebrew-tap repository, with Contents read and write", err)
                self.assertIn("as a secret of the release environment (RELEASING.md, Repository settings), and re-run this job", err)
                self.assertEqual(github.requests, [])

    def test_a_token_no_header_can_carry_is_refused_unsent(self):
        for token in (f"{TOKEN}\nX-Other: 1", f"github_pat {SECRET}", f"{TOKEN}\u00e9"):
            with self.subTest(token=token.encode("unicode_escape")):
                github = GitHub()
                code, _, err = self.run_job(github, token=token)
                self.assertEqual(code, 1)
                self.assertIn("HOMEBREW_TAP_TOKEN holds a space or a character no GitHub token has", err)
                self.assertEqual(github.requests, [])
        # White space around it, as a pasted secret can have, is not part of it.
        github = GitHub()
        code, _, err = self.run_job(github, token=f" {TOKEN}\n")
        self.assertEqual(code, 0, err)
        self.assertEqual(github.tap, formula())

    def test_a_repository_github_does_not_show_is_refused(self):
        hints = {
            401: "GitHub does not take HOMEBREW_TAP_TOKEN, which is wrong, expired or revoked",
            403: "the token may not read it, or GitHub is limiting its requests",
            404: "the repository does not exist yet, or the token cannot see it",
            500: "it is unknown whether the tap can be written: re-run the failed job",
        }
        for status, hint in hints.items():
            with self.subTest(status=status):
                github = GitHub(tap=formula("1.2.2"), repository=status)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                said = {401: "Bad credentials", 404: "Not Found"}.get(status, "Forbidden")
                self.assertIn(f"GitHub answered {status} for the tap repository {TAP} (GitHub: {said}): {hint}", err)
                self.assertEqual((github.api(), github.writes), ([f"GET {REPOSITORY}"], []))

    def test_a_tap_file_github_cannot_show_is_not_replaced(self):
        # Found or not found are answers; anything else leaves the tap's
        # state unknown, a redirect included: no request with the token
        # follows one.
        for status in (301, 403, 500, 502):
            with self.subTest(status=status):
                github = GitHub(tap=formula("1.2.2"), read=status)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(
                    f"GitHub answered {status} for {PATH} in {TAP} (GitHub: Server Error), so it is unknown what the tap holds; "
                    "re-run the failed job\n",
                    err,
                )
                self.assertEqual(github.writes, [])

    def test_an_answer_that_is_no_file_is_not_replaced(self):
        # What the API answers for the tap's file, an older release's
        # formula: the two cases built on it differ from it in `type` alone.
        held = formula("1.2.2")
        a_file = {"type": "file", "encoding": "base64", "content": base64.encodebytes(held).decode(), "sha": blob_sha(held)}
        answers = {
            "a directory": json.dumps([{"type": "file", "path": f"{PATH}/crabcrop.rb"}]).encode(),
            "a file too large for the API to inline": json.dumps({"type": "file", "encoding": "none", "content": "", "sha": "0" * 40}).encode(),
            "a symbolic link": json.dumps({**a_file, "type": "symlink", "target": "other.rb"}).encode(),
            "a submodule": json.dumps({**a_file, "type": "submodule", "submodule_git_url": "https://github.com/crabcrop/other.git"}).encode(),
            "content that is not base64": json.dumps({"type": "file", "encoding": "base64", "content": "a", "sha": "0" * 40}).encode(),
            "no blob": json.dumps({"type": "file", "encoding": "base64", "content": ""}).encode(),
            "a blob that is no SHA": json.dumps({"type": "file", "encoding": "base64", "content": "", "sha": None}).encode(),
            "not JSON": b"<html>",
            "JSON nested deeper than json reads": b"[" * 200000,
        }
        for case, body in answers.items():
            with self.subTest(case=case):
                github = GitHub(tap=formula("1.2.2"))

                def request(method, url, headers=None, data=None, fake=github.request, body=body):
                    return (200, body) if (method, url) == ("GET", CONTENTS) else fake(method, url, headers, data)

                github.request = request
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"GitHub's answer for {PATH} in {TAP} is not a file with its content", err)
                self.assertEqual(github.writes, [])

    def test_a_write_github_refuses_fails_the_job(self):
        hints = {
            401: "GitHub does not take HOMEBREW_TAP_TOKEN",
            403: f"the token may not write there: give it Contents read and write on {TAP}",
            404: f"the token may not write there: give it Contents read and write on {TAP}",
            409: "the file changed in the tap while this job ran, or a rule on the tap's branch refuses a direct commit: re-running "
            "the failed job gets past the first, and the second needs the rule changed (RELEASING.md, The tap's first formula)",
            422: "GitHub did not take the request, as when the file appeared in the tap while this job ran: re-run the failed job",
            500: "it is unknown whether the tap changed: re-run the failed job, which writes nothing twice",
        }
        for status, hint in hints.items():
            with self.subTest(status=status):
                old = formula("1.2.2")
                github = GitHub(tap=old, write=status)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"GitHub answered {status} to the write of {PATH} in {TAP} (GitHub: Server Error): {hint}", err)
                # GitHub answers 403 while it limits requests too, and
                # only that answer gets the other causes.
                others = "If GitHub's words name a rate limit instead, the token is fine: wait, then re-run the failed job. "
                others += "If they name a rule on the tap's branch, change the rule (RELEASING.md, The tap's first formula)\n"
                self.assertEqual(err.endswith(f", and re-run this job. {others}"), status == 403, err)
                self.assertEqual((len(github.writes), github.tap), (1, old))
                # Nothing is read back after a write that failed.
                self.assertEqual(github.api()[-1], f"PUT {CONTENTS}")

    def test_a_file_that_changes_under_the_job_is_a_conflict_not_an_overwrite(self):
        # Between the read and the write someone commits to the tap: the
        # write names the blob that was read, and GitHub answers 409.
        old, theirs = formula("1.2.2"), formula("1.2.2") + b"# edited\n"
        github = GitHub(tap=old)
        fake = github.request

        def request(method, url, headers=None, body=None):
            if method == "PUT":
                github.tap = theirs
            return fake(method, url, headers, body)

        github.request = request
        code, _, err = self.run_job(github)
        self.assertEqual(code, 1)
        self.assertIn(f"GitHub answered 409 to the write of {PATH} in {TAP} (GitHub: {PATH} does not match {blob_sha(old)})", err)
        self.assertEqual(github.tap, theirs)
        # A file that appears where there was none: the write names no blob.
        github = GitHub(tap=None)
        fake = github.request
        github.request = request
        code, _, err = self.run_job(github)
        self.assertEqual(code, 1)
        self.assertIn('GitHub answered 422 to the write of Formula/crabcrop.rb in crabcrop/homebrew-tap (GitHub: Invalid request. "sha" wasn\'t supplied.)', err)

    def test_a_read_back_with_other_bytes_fails_the_job(self):
        old = formula("1.2.2")
        cases = {"the file as it was": lambda sent: old, "one byte more": lambda sent: sent + b"\n", "no file": lambda sent: None}
        for case, stores in cases.items():
            with self.subTest(case=case):
                github = GitHub(tap=old, stores=stores)
                code, _, err = self.run_job(github)
                self.assertEqual(code, 1)
                self.assertIn(f"GitHub took the write of {PATH}, but {TAP} has not shown those bytes within 0 s; re-run the failed job", err)
                self.assertEqual(github.api()[-2:], [f"PUT {CONTENTS}", f"GET {CONTENTS}"])

    def test_a_read_back_github_cannot_show_says_the_write_was_taken(self):
        github = GitHub(tap=formula("1.2.2"))
        fake = github.request

        def request(method, url, headers=None, body=None):
            if github.writes and (method, url) == ("GET", CONTENTS):
                github.requests.append((method, url, dict(headers or {}), body))
                return answer(502, message="Server Error")
            return fake(method, url, headers, body)

        github.request = request
        code, _, err = self.run_job(github)
        self.assertEqual(code, 1)
        self.assertEqual(
            err,
            f"publish_homebrew_tap.py: GitHub took the write of {PATH}, but {TAP} could not be read back afterwards "
            f"(GitHub answered 502 for {PATH} in {TAP} (GitHub: Server Error), so it is unknown what the tap holds); "
            "re-run the failed job, which reads the tap again and writes only what is missing\n",
        )
        self.assertEqual((len(github.writes), github.tap), (1, formula()))
        self.assertEqual(github.api()[-2:], [f"PUT {CONTENTS}", f"GET {CONTENTS}"])
        # The re-run finds the release's bytes there and writes nothing.
        github.request = fake
        code, lines, err = self.run_job(github)
        self.assertEqual(code, 0, err)
        self.assertEqual(lines, [f"{TAP} already has the crabcrop.rb of release v1.2.3 as {PATH}; nothing to publish"])
        self.assertEqual(len(github.writes), 1)

    def test_the_read_back_waits_for_github_to_show_the_write(self):
        github = GitHub(tap=formula("1.2.2"), lag=2)
        code, lines, err = self.run_job(github, wait="60")
        self.assertEqual(code, 0, err)
        self.assertEqual(len(github.writes), 1)
        self.assertEqual(github.api()[-3:], [f"GET {CONTENTS}"] * 3)
        self.assertEqual(self.slept, [pt.POLL, pt.POLL])
        self.assertIn(f"{TAP} has crabcrop 1.2.3 as {PATH}", lines)

    def test_no_answer_at_all_is_one_line(self):
        github = GitHub()

        def unreachable(method, url, headers=None, body=None):
            github.requests.append((method, url, dict(headers or {}), body))
            raise pt.Refusal(f"could not reach {url}: timed out")

        github.request = unreachable
        code, _, err = self.run_job(github)
        self.assertEqual(code, 1)
        self.assertEqual(err, f"publish_homebrew_tap.py: could not reach {DOWNLOADS}/v1.2.3/crabcrop.rb: timed out\n")

    def test_githubs_words_are_quoted_on_one_line_without_the_token(self):
        said = pt.said({"message": f"Bad credentials\n\nfor {TOKEN}\r\n::add-mask::x " + "y" * 300}, TOKEN)
        self.assertTrue(said.startswith(" (GitHub: Bad credentials for [token] ::add-mask::x yyy"), said)
        self.assertNotIn("\n", said)
        self.assertLessEqual(len(said), 220)
        for nothing in (None, [], {"message": ""}, {"message": 7}, {"documentation_url": "https://docs.github.com"}):
            self.assertEqual(pt.said(nothing, TOKEN), "")

    def test_githubs_words_with_a_piece_of_the_token_are_withheld(self):
        withheld = " (GitHub's words are withheld: they repeat part of the token)"
        echoes = {
            "broken over two lines": f"Bad credentials. Authorization: Bearer {TOKEN[:30]}\n{TOKEN[30:]}",
            "broken by a space": f"Bad credentials for {TOKEN[:20]} {TOKEN[20:]}",
            "its first half": f"Bad credentials for {TOKEN[:23]}",
            "its last characters": f"Bad credentials for ...{TOKEN[-12:]}",
            "a whole copy and half of another": f"Bad credentials for {TOKEN} and {TOKEN[:23]}",
        }
        for case, message in echoes.items():
            with self.subTest(case=case):
                self.assertEqual(pt.said({"message": message}, TOKEN), withheld)
        # The start every token of its kind has is no part of the
        # secret, and words that name it alone are quoted.
        self.assertEqual(
            pt.said({"message": "Tokens that start with github_pat_ need the organization's approval"}, TOKEN),
            " (GitHub: Tokens that start with github_pat_ need the organization's approval)",
        )
        self.assertEqual(pt.said({"message": f"Bad credentials for {TOKEN}"}, TOKEN), " (GitHub: Bad credentials for [token])")

    def test_a_broken_copy_of_the_token_in_githubs_answer_is_not_printed(self):
        # The whole job, under Actions and outside: run_job looks for
        # the token's pieces in everything printed.
        for actions in (False, True):
            with self.subTest(actions=actions):
                github = GitHub()
                fake = github.request

                def request(method, url, headers=None, body=None, fake=fake, github=github):
                    if (method, url) == ("GET", REPOSITORY):
                        github.requests.append((method, url, dict(headers or {}), body))
                        return answer(401, message=f"Bad credentials. Authorization: Bearer {TOKEN[:30]}\n{TOKEN[30:]}")
                    return fake(method, url, headers, body)

                github.request = request
                code, _, err = self.run_job(github, actions=actions)
                self.assertEqual(code, 1)
                self.assertIn(
                    f"GitHub answered 401 for the tap repository {TAP} (GitHub's words are withheld: they repeat part of the token): "
                    "GitHub does not take HOMEBREW_TAP_TOKEN",
                    self.stdout if actions else err,
                )
                self.assertEqual(github.writes, [])

    def test_a_failure_under_actions_is_an_annotation(self):
        github = GitHub(repository=404)
        code, _, err = self.run_job(github, actions=True)
        self.assertEqual((code, err), (1, ""))
        self.assertTrue(self.stdout.startswith(f"::error title=Homebrew tap publish::GitHub answered 404 for the tap repository {TAP}"), self.stdout)
        self.assertEqual(self.stdout.count("\n"), 1)

    def test_the_script_sends_the_token_as_a_bearer_token(self):
        seen = []
        pt.github(lambda *args: seen.append(args) or (200, b"{}"), "GET", f"/repos/{TAP}", TOKEN)
        pt.github(lambda *args: seen.append(args) or (200, b"{}"), "PUT", f"/repos/{TAP}/contents/{PATH}", TOKEN, {"message": "crabcrop 1.2.3"})
        self.assertEqual(
            seen,
            [
                ("GET", REPOSITORY, {"Accept": "application/vnd.github+json", "Authorization": f"Bearer {TOKEN}"}, None),
                (
                    "PUT",
                    CONTENTS,
                    {"Accept": "application/vnd.github+json", "Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
                    b'{"message": "crabcrop 1.2.3"}',
                ),
            ],
        )

    def test_another_tap_and_path_are_the_ones_written(self):
        github = GitHub()
        fake, seen = github.request, []

        def request(method, url, headers=None, body=None):
            if url.startswith("https://api.github.com/"):
                seen.append(f"{method} {url}")
                url = url.replace("/repos/a-user/homebrew-tools", f"/repos/{TAP}").replace("/contents/HomebrewFormula/crab.rb", f"/contents/{PATH}")
            return fake(method, url, headers, body)

        github.request = request
        code, _, err = self.run_job(github, args=["--tap", "a-user/homebrew-tools", "--path", "HomebrewFormula/crab.rb"])
        self.assertEqual(code, 0, err)
        there = "https://api.github.com/repos/a-user/homebrew-tools"
        self.assertEqual(seen, [f"GET {there}", *(f"{verb} {there}/contents/HomebrewFormula/crab.rb" for verb in ("GET", "PUT", "GET"))])

    def test_bad_arguments_publish_nothing(self):
        for args in (
            ["--tag", "1.2.3"],
            ["--tag", "v1.2"],
            ["--tag", "latest"],
            # 1.2.3 in Arabic-Indic digits, which no URL can carry.
            ["--tag", "v\u0661.\u0662.\u0663"],
            ["--tag", "v1.2.3", "--tap", "homebrew-tap"],
            ["--tag", "v1.2.3", "--tap", "crabcrop/.."],
            ["--tag", "v1.2.3", "--tap", "crabcrop/homebrew-tap/contents"],
            ["--tag", "v1.2.3", "--tap", "crabcrop/homebrew-tap?ref=x"],
            ["--tag", "v1.2.3", "--path", "../crabcrop.rb"],
            ["--tag", "v1.2.3", "--path", "/Formula/crabcrop.rb"],
            ["--tag", "v1.2.3", "--path", "Formula/crabcrop.txt"],
            ["--tag", "v1.2.3", "--path", ".github/workflows/tests.rb"],
            ["--tag", "v1.2.3", "--path", "Formula/crabcrop.rb?ref=x"],
            ["--tag", "v1.2.3", "--wait", "-1"],
        ):
            with self.subTest(args=args):
                github = GitHub()
                with mock.patch.dict(os.environ, {"HOMEBREW_TAP_TOKEN": TOKEN}), contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertEqual(pt.main(args, request=github.request, out=lambda line: None), 2)
                self.assertIn("usage: --tag must be vX.Y.Z", err.getvalue())
                self.assertNotIn(SECRET, err.getvalue())
                self.assertEqual(github.requests, [])


class Recorder(http.server.BaseHTTPRequestHandler):
    """Answers on this machine, and records what it was asked.

    Under /api/ it answers as `github`'s api.github.com does. Under
    /web/ it is github.com, which sends a download on to the host that
    holds the file, here /asset/.
    """

    seen = []
    github = None
    PATHS = {
        "/file": (200, {}, b"the file\n"),
        "/absent": (404, {}, b'{"message": "Not Found"}'),
        "/moved": (302, {"Location": "/file"}, b"moved"),
        "/large": (200, {}, b"x" * (pt.LIMIT + 2)),
        # The connection ends before the nine bytes of /file have all gone.
        "/short": (200, {"Content-Length": "9"}, b"the "),
        # Four bytes in one chunk, and a length the chunks do not have.
        "/chunked": (200, {"Transfer-Encoding": "chunked", "Content-Length": "9"}, b"4\r\nthe \r\n0\r\n\r\n"),
        # A chunk of nine bytes that ends after four, and a whole chunk
        # that no last chunk follows.
        "/chunk-cut": (200, {"Transfer-Encoding": "chunked"}, b"9\r\nthe "),
        "/chunks-unended": (200, {"Transfer-Encoding": "chunked"}, b"4\r\nthe \r\n"),
    }

    def answer(self):
        sent = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        Recorder.seen.append((self.command, self.path, self.headers, sent))
        headers = {}
        if self.path.startswith("/api/"):
            status, body = Recorder.github.request(self.command, f"https://api.github.com/{self.path[5:]}", dict(self.headers.items()), sent)
        elif self.path.startswith("/web/"):
            status, headers, body = 302, {"Location": f"/asset/{self.path[5:]}"}, b""
        elif self.path.startswith("/asset/"):
            status, body = Recorder.github.request(self.command, f"https://github.com/{self.path[7:]}", dict(self.headers.items()))
        else:
            status, headers, body = self.PATHS[self.path]
            status = 201 if self.command == "PUT" and status == 200 else status
        self.send_response(status)
        for name, value in {"Content-Length": str(len(body)), **headers}.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_PUT = answer

    def log_message(self, format, *args):
        pass


class Requests(unittest.TestCase):
    """The requests as the script sends them, to a server on this machine."""

    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Recorder)
        cls.base = f"http://127.0.0.1:{cls.server.server_address[1]}"
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        # Local test traffic must never leave through a proxy.
        cls.env = mock.patch.dict(os.environ, {"NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1"})
        cls.env.start()

    @classmethod
    def tearDownClass(cls):
        cls.env.stop()
        cls.server.shutdown()
        cls.server.server_close()
        cls.thread.join()

    def setUp(self):
        Recorder.seen.clear()

    def paths(self):
        return [f"{method} {path}" for method, path, _, _ in Recorder.seen]

    def test_a_request_with_the_token_follows_no_redirect(self):
        status, body = pt.http_request("GET", f"{self.base}/moved", {"Authorization": f"Bearer {TOKEN}"})
        self.assertEqual((status, body), (302, b"moved"))
        self.assertEqual(self.paths(), ["GET /moved"], "the token went on to where the redirect points")
        # However the header is spelled.
        self.assertEqual(pt.http_request("GET", f"{self.base}/moved", {"authorization": f"Bearer {TOKEN}"})[0], 302)

    def test_a_download_follows_its_redirect(self):
        # github.com serves a release's file through one.
        self.assertEqual(pt.http_request("GET", f"{self.base}/moved"), (200, b"the file\n"))
        self.assertEqual(self.paths(), ["GET /moved", "GET /file"])
        self.assertFalse([headers for _, _, headers, _ in Recorder.seen if "Authorization" in headers])

    def test_a_status_that_is_no_success_is_still_an_answer(self):
        self.assertEqual(pt.http_request("GET", f"{self.base}/absent"), (404, b'{"message": "Not Found"}'))
        self.assertEqual(pt.http_request("GET", f"{self.base}/absent", {"Authorization": f"Bearer {TOKEN}"})[0], 404)

    def test_a_write_sends_its_headers_and_its_body(self):
        headers = {"Accept": "application/vnd.github+json", "Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        self.assertEqual(pt.http_request("PUT", f"{self.base}/file", headers, b'{"message": "crabcrop 1.2.3"}'), (201, b"the file\n"))
        ((method, path, sent, body),) = Recorder.seen
        self.assertEqual((method, path, body), ("PUT", "/file", b'{"message": "crabcrop 1.2.3"}'))
        self.assertEqual({name: sent.get(name) for name in headers}, headers)

    def test_the_whole_job_over_real_requests(self):
        # The fake GitHub behind the server: the job's own requests go
        # out, and the server reads the headers that arrived.
        old = formula("1.2.2")
        Recorder.github = github = GitHub(tap=old)

        def request(method, url, headers=None, body=None):
            local = url.replace("https://api.github.com/", f"{self.base}/api/").replace("https://github.com/", f"{self.base}/web/")
            return pt.http_request(method, local, headers, body)

        lines = []
        with mock.patch.dict(os.environ, {"HOMEBREW_TAP_TOKEN": TOKEN}):
            code = pt.main(["--tag", "v1.2.3", "--wait", "0"], request=request, out=lines.append)
        self.assertEqual((code, github.tap), (0, formula()), lines)
        self.assertEqual([write.get("sha") for write in github.writes], [blob_sha(old)])
        downloads = "dayvson/crabcrop/releases/download/v1.2.3"
        tap = f"/api/repos/{TAP}"
        self.assertEqual(
            self.paths(),
            [
                f"GET /web/{downloads}/crabcrop.rb",
                f"GET /asset/{downloads}/crabcrop.rb",
                f"GET /web/{downloads}/sha256.sum",
                f"GET /asset/{downloads}/sha256.sum",
                f"GET {tap}",
                f"GET {tap}/contents/{PATH}",
                f"PUT {tap}/contents/{PATH}",
                f"GET {tap}/contents/{PATH}",
            ],
        )
        # The token arrived with the requests to the API, and with no other.
        for method, path, headers, sent in Recorder.seen:
            with self.subTest(request=f"{method} {path}"):
                self.assertEqual(headers.get("Authorization"), f"Bearer {TOKEN}" if path.startswith("/api/") else None)
                self.assertNotIn(SECRET, path)
                self.assertNotIn(SECRET.encode(), sent)
                self.assertEqual([name for name, value in headers.items() if SECRET in value and name != "Authorization"], [])

    def test_no_more_is_read_than_a_formula_can_be(self):
        status, body = pt.http_request("GET", f"{self.base}/large")
        self.assertEqual((status, len(body)), (200, pt.LIMIT + 1))
        with self.assertRaises(pt.Refusal) as caught:
            pt.release_file(lambda method, url: (200, body), "1.2.3", "crabcrop.rb")
        self.assertIn(f"is larger than {pt.LIMIT} bytes", str(caught.exception))

    def test_an_answer_cut_short_is_a_refusal(self):
        # read() returns the part that arrived and raises nothing, and a
        # formula cut after its last sha256 passes every check of its lines.
        for headers in ({}, {"Authorization": f"Bearer {TOKEN}"}):
            with self.subTest(headers=sorted(headers)):
                with self.assertRaises(pt.Refusal) as caught:
                    pt.http_request("GET", f"{self.base}/short", headers)
                self.assertEqual(
                    str(caught.exception),
                    f"{self.base}/short sent 4 of the 9 bytes its Content-Length names, so its answer is cut short; re-run the failed job",
                )
        # The whole of it is an answer, and so is a chunked one, which
        # ends where its last chunk says: a cut there is the reader's to tell.
        self.assertEqual(pt.http_request("GET", f"{self.base}/file"), (200, b"the file\n"))
        self.assertEqual(pt.http_request("GET", f"{self.base}/chunked"), (200, b"the "))

    def test_a_chunked_answer_cut_short_is_a_refusal(self):
        # The host was reached and answered, so this is not the
        # refusal of a host that could not be reached.
        for path in ("/chunk-cut", "/chunks-unended"):
            for headers in ({}, {"Authorization": f"Bearer {TOKEN}"}):
                with self.subTest(path=path, headers=sorted(headers)):
                    with self.assertRaises(pt.Refusal) as caught:
                        pt.http_request("GET", f"{self.base}{path}", headers)
                    self.assertEqual(
                        str(caught.exception),
                        f"{self.base}{path} sent part of its answer and then ended it, so its answer is cut short; re-run the failed job",
                    )

    def test_a_host_that_never_answers_is_a_refusal(self):
        # It takes the request and holds it, so only the script's own
        # bound ends the wait. Without one this case fails when the host
        # lets go, with another reason than a timeout.
        listener = socket.create_server(("127.0.0.1", 0))
        listener.settimeout(10)
        let_go = threading.Event()

        def hold():
            try:
                connection, _ = listener.accept()
            except OSError:
                return
            with connection:
                let_go.wait(10)

        holder = threading.Thread(target=hold, daemon=True)
        holder.start()
        self.addCleanup(listener.close)
        self.addCleanup(holder.join)
        self.addCleanup(let_go.set)
        url = f"http://127.0.0.1:{listener.getsockname()[1]}/file"
        with mock.patch.object(pt, "TIMEOUT", 0.2), self.assertRaises(pt.Refusal) as caught:
            pt.http_request("GET", url, {"Authorization": f"Bearer {TOKEN}"})
        message = str(caught.exception)
        self.assertTrue(message.startswith(f"could not reach {url}: "), message)
        self.assertIn("timed out", message)

    def test_no_answer_is_a_refusal(self):
        closed = http.server.HTTPServer(("127.0.0.1", 0), Recorder)
        url = f"http://127.0.0.1:{closed.server_address[1]}/file"
        closed.server_close()
        for headers in ({}, {"Authorization": f"Bearer {TOKEN}"}):
            with self.subTest(headers=sorted(headers)):
                with self.assertRaises(pt.Refusal) as caught:
                    pt.http_request("GET", url, headers)
                message = str(caught.exception)
                self.assertTrue(message.startswith(f"could not reach {url}: "), message)
                self.assertNotIn("\n", message)
                self.assertNotIn(SECRET, message)


if __name__ == "__main__":
    unittest.main()
