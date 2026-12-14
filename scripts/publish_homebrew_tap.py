#!/usr/bin/env python3
"""Put a release's Homebrew formula in the tap, each version once.

The release workflow's publish-homebrew-tap job runs this (issue #894)
once host has published the GitHub Release:

    python3 scripts/publish_homebrew_tap.py --tag v1.2.3

Homebrew installs a formula from a tap only, never from a file or a URL,
so the crabcrop.rb a release carries can be installed once it is in the
tap, the repository crabcrop/homebrew-tap, as Formula/crabcrop.rb: the
file `brew install crabcrop/tap/crabcrop` reads. The script copies the
release's own file there byte for byte, and nothing of its own making:
the host job generated that file, with scripts/release_formula.py,
before the release was published.

- A prerelease is skipped before anything is read. The tap holds one
  formula, the version brew installs and upgrades to, and the host job
  makes no formula for a prerelease.
- The token is HOMEBREW_TAP_TOKEN, a secret of the `release`
  environment (RELEASING.md, Repository settings): a fine-grained GitHub
  token whose resource owner is the crabcrop organization, limited to
  the homebrew-tap repository, with Contents read and write and nothing
  else. It goes into the Authorization header of the requests to
  api.github.com, which follow no redirect, and nowhere else: never
  into a URL, and never into anything printed. Without it the job stops
  before it reads anything and says so.
- The formula must describe the release. The script downloads
  crabcrop.rb and sha256.sum from the published release, without the
  token, and checks that the formula's download URLs are the release's
  four tarballs, one for each target, each with the digest sha256.sum
  gives it, and that the whole file is the text
  scripts/release_formula.py prints for that version and those digests.
  The job runs at the tagged commit, so that is the generator the host
  job ran, and a file that arrived cut short or changed is not that
  text. Otherwise nothing is read from the tap or written to it.
- The tap's file is read through the GitHub REST API. When it already
  holds the release's bytes there is nothing to publish: an earlier
  attempt of the job wrote them, so re-running the failed job writes
  nothing twice. When it holds a newer release the script stops: the
  tap never moves back, and versions compare number by number, so
  1.10.0 is newer than 1.9.0. When it holds this release with other
  bytes, someone changed the file in the tap, and the script stops and
  leaves it. A tap with no such file yet (404) gets it as a new file.
  Any other answer stops the job, since the script cannot tell what
  the tap holds.
- The write is one commit on the tap's default branch, `crabcrop
  X.Y.Z`. The script then reads the file back: the tap must hold the
  bytes that were sent.

Usage: publish_homebrew_tap.py --tag vX.Y.Z [--tap OWNER/REPO]
       [--path FILE] [--wait SECONDS]
The token comes from HOMEBREW_TAP_TOKEN.
"""
import argparse
import base64
import http.client
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

import release_formula

API = "https://api.github.com"
# Where a release's files are downloaded from, which is also the start
# of every URL scripts/release_formula.py writes into the formula.
RELEASES = "https://github.com/dayvson/crabcrop/releases/download"
TAP = "crabcrop/homebrew-tap"
TAP_FORMULA = "Formula/crabcrop.rb"
# The targets dist builds a tarball for (dist-workspace.toml), which
# are the four the formula installs.
TARGETS = ("aarch64-apple-darwin", "aarch64-unknown-linux-gnu", "x86_64-apple-darwin", "x86_64-unknown-linux-gnu")
# re.ASCII: without it `\d` also takes the digits of other scripts,
# which no release tag has and no URL can carry.
TAG = re.compile(r"v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)", re.ASCII)
REPOSITORY = re.compile(r"[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?/(?!\.{1,2}$)[A-Za-z0-9._-]+")
# A formula file in the tap: no part of the path starts with a dot, so
# none is `..` and none is the tap's own .github directory.
RUBY_FILE = re.compile(r"(?:[A-Za-z0-9_-][A-Za-z0-9._-]*/)*[A-Za-z0-9_-][A-Za-z0-9._-]*\.rb")
URL_LINE = re.compile(r'url "([^"\s]*)"')
SHA_LINE = re.compile(r'sha256 "([^"\s]*)"')
# No formula and no sha256.sum comes near this size.
LIMIT = 1 << 20
POLL = 5
# The seconds one request may take, far below the job's own timeout: a
# host that takes a request and never answers ends the job with a reason.
TIMEOUT = 30


class Refusal(Exception):
    """A reason to stop before, or instead of, the write to the tap."""


def is_prerelease(version):
    """A SemVer pre-release part (before any build metadata) makes a prerelease."""
    return "-" in version.split("+", 1)[0]


def numeric(version):
    """(X, Y, Z) for a plain X.Y.Z, which compares number by number; None for any other version."""
    match = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)", version, re.ASCII)
    return tuple(int(part) for part in match.groups()) if match else None


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect is the answer, not a second request to wherever it points."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def http_request(method, url, headers=None, body=None):
    """Send one request; (status, body bytes). A request that gets no answer, or part of one, raises Refusal.

    A request with an Authorization header follows no redirect, so the
    token reaches only the host it was sent to, and a 3xx comes back as
    its status. The release's files need no token and are served
    through a redirect, which those requests follow.
    """
    headers = dict(headers or {})
    with_token = any(name.lower() == "authorization" for name in headers)
    opener = urllib.request.build_opener(NoRedirect) if with_token else urllib.request.build_opener()
    try:
        try:
            response = opener.open(urllib.request.Request(url, data=body, headers=headers, method=method), timeout=TIMEOUT)
            status = response.status
        except urllib.error.HTTPError as err:
            response, status = err, err.code
        with response:
            data = response.read(LIMIT + 1)
            sized = "Transfer-Encoding" not in response.headers
            announced = response.headers.get("Content-Length", "")
    except http.client.IncompleteRead as err:
        # Before the clause below, which would take it as well: the
        # host was reached and answered, in chunks that ended early.
        raise Refusal(f"{url} sent part of its answer and then ended it, so its answer is cut short; re-run the failed job") from err
    except (urllib.error.URLError, http.client.HTTPException, OSError) as err:
        raise Refusal(f"could not reach {url}: {' '.join(str(err).split())}") from err
    # read() returns what arrived when the connection ends before the
    # body does, and raises nothing: only the length shows it.
    if sized and re.fullmatch(r"[0-9]{1,15}", announced) and len(data) < min(int(announced), LIMIT + 1):
        raise Refusal(
            f"{url} sent {len(data)} of the {announced} bytes its Content-Length names, so its answer is cut short; "
            "re-run the failed job"
        )
    return status, data


def usable_token(token, tap):
    """The token as a header can carry it; without one, or with one no header can carry, a Refusal."""
    owner, repo = tap.split("/", 1)
    token = (token or "").strip()
    where = "as a secret of the release environment (RELEASING.md, Repository settings), and re-run this job"
    if not token:
        raise Refusal(
            f"HOMEBREW_TAP_TOKEN is not set, so nothing can be written to {tap}: add it, a fine-grained GitHub token "
            f"whose resource owner is {owner}, limited to the {repo} repository, with Contents read and write, {where}"
        )
    if not re.fullmatch(r"[!-~]+", token):
        raise Refusal(f"HOMEBREW_TAP_TOKEN holds a space or a character no GitHub token has: save the token again {where}")
    return token


def release_file(request, version, name):
    """The bytes of one file of the published release, read without the token."""
    url = f"{RELEASES}/v{version}/{name}"
    status, body = request("GET", url)
    if status == 404:
        raise Refusal(
            f"{url} answered 404: the release v{version} is not published or carries no {name}, "
            "and the tap takes only the formula a published release carries"
        )
    if status != 200:
        raise Refusal(f"{url} answered {status}, so the release's {name} could not be read; re-run the failed job")
    if len(body) > LIMIT:
        raise Refusal(f"{url} is larger than {LIMIT} bytes, which no {name} is")
    return body


def release_digests(sums):
    """The digest sha256.sum gives each file name; None for a name it lists twice, where neither line can be taken."""
    digests = {}
    for line in sums.splitlines():
        parts = line.split()
        if len(parts) != 2:
            continue
        # sha256sum writes `*` before a file it read in binary mode.
        name = parts[1].lstrip("*")
        digests[name] = None if name in digests else parts[0]
    return digests


def formula_problems(formula, sums, version):
    """Why this crabcrop.rb is not the formula of release `version`, whose sha256.sum is `sums`; empty when it is."""
    base = f"{RELEASES}/v{version}/"
    tarballs = [f"crabcrop-{target}.tar.xz" for target in TARGETS]
    digests = release_digests(sums)
    lines = [line.strip() for line in formula.splitlines()]
    problems, found = [], {}
    for at, line in enumerate(lines):
        if re.match(r"sha256\b", line) and not (at and URL_LINE.fullmatch(lines[at - 1])):
            problems.append(f"line {at + 1} gives a sha256 to no url")
        # `url :stable` is the livecheck block's own, and downloads nothing.
        if not re.match(r"url\b", line) or line == "url :stable":
            continue
        match = URL_LINE.fullmatch(line)
        if not match:
            problems.append(f'line {at + 1} is a url line of another form than `url "..."`')
            continue
        url = match.group(1)
        name = url[len(base) :] if url.startswith(base) else None
        if name not in tarballs:
            problems.append(f"{url} is not one of the four tarballs of v{version}")
        elif name in found:
            problems.append(f"{name} has two url lines")
        else:
            digest = SHA_LINE.fullmatch(lines[at + 1]) if at + 1 < len(lines) else None
            found[name] = digest.group(1) if digest else None
    for name in tarballs:
        listed = digests.get(name)
        if name not in found:
            problems.append(f"it has no url for {name}")
        elif found[name] is None:
            problems.append(f"no sha256 follows the url for {name}")
        elif listed is None or not re.fullmatch(r"[0-9a-f]{64}", listed):
            problems.append(f"the release's sha256.sum gives no one sha256 for {name}")
        elif found[name] != listed:
            problems.append(f"its sha256 for {name} is {found[name]}, and the release's sha256.sum has {listed}")
    if not problems:
        # The eight lines are right. The rest must be too: a file cut
        # short after its last sha256 has all eight and is not Ruby.
        try:
            whole = release_formula.formula(version, digests, "the release's sha256.sum")
        except release_formula.Refusal as err:
            return [f"scripts/release_formula.py prints no formula for that release ({err})"]
        if formula != whole:
            ours, theirs = formula.splitlines(keepends=True), whole.splitlines(keepends=True)
            same = next((at for at, pair in enumerate(zip(ours, theirs)) if pair[0] != pair[1]), min(len(ours), len(theirs)))
            problems.append(
                f"from line {same + 1} on it is not the formula scripts/release_formula.py prints for v{version} "
                f"with those digests ({len(formula)} characters, where that formula has {len(whole)})"
            )
    return problems


def formula_version(formula):
    """(X, Y, Z) of the one release a formula is for; None when it names none, several, or one that is not X.Y.Z."""
    named = set(re.findall(r'(?m)^\s*url "[^"\s]*/releases/download/v([^/"\s]+)/', formula))
    # A formula may also state its version, as the ones generated
    # before issue #894 did.
    named.update(re.findall(r'(?m)^\s*version "([^"]*)"', formula))
    return numeric(named.pop()) if len(named) == 1 else None


def spelled(version):
    return ".".join(str(part) for part in version)


def github(request, method, path, token, payload=None):
    """One GitHub REST request with the token; (status, the JSON it answered or None)."""
    headers = {"Accept": "application/vnd.github+json", "Authorization": f"Bearer {token}"}
    body = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, raw = request(method, f"{API}{path}", headers, body)
    try:
        return status, json.loads(raw.decode("utf-8"))
    except (ValueError, RecursionError):
        # Not JSON, or JSON nested deeper than json reads.
        return status, None


def said(answer, token):
    """GitHub's own words for a refusal, on one line and without the token; empty when it gave none.

    A whole copy of the token is replaced. Words that still carry eight
    characters in a row of it once their white space is gone, as a copy
    broken over two lines or half of one would, are not quoted at all.
    """
    message = answer.get("message") if isinstance(answer, dict) else None
    if not isinstance(message, str) or not message.strip():
        return ""
    words = " ".join(message.split()).replace(token, "[token]")
    # The start every token of its kind has is no part of the secret,
    # and GitHub's words may name it.
    secret = re.sub(r"\A(?:github_pat|gh[a-z])_", "", token) or token
    packed = "".join(words.split())
    if any(secret[at : at + 8] in packed for at in range(max(1, len(secret) - 7))):
        return " (GitHub's words are withheld: they repeat part of the token)"
    return f" (GitHub: {words[:200]})"


def check_tap(request, tap, token):
    """Stop unless GitHub shows the tap repository to the token."""
    status, answer = github(request, "GET", f"/repos/{tap}", token)
    if status == 200:
        return
    settings = "(RELEASING.md, Repository settings), and re-run this job"
    why = {
        401: f"GitHub does not take HOMEBREW_TAP_TOKEN, which is wrong, expired or revoked: replace the secret {settings}",
        403: f"the token may not read it, or GitHub is limiting its requests: check the token's repository access {settings}",
        404: f"the repository does not exist yet, or the token cannot see it: create it, or check the token's repository access {settings}",
    }.get(status, "it is unknown whether the tap can be written: re-run the failed job")
    raise Refusal(f"GitHub answered {status} for the tap repository {tap}{said(answer, token)}: {why}")


def contents_path(tap, path):
    return f"/repos/{tap}/contents/{urllib.parse.quote(path)}"


def tap_file(request, tap, path, token):
    """(bytes, blob SHA) of the tap's file on its default branch; (None, None) when the tap has no such file."""
    status, answer = github(request, "GET", contents_path(tap, path), token)
    if status == 404:
        return None, None
    if status != 200:
        raise Refusal(
            f"GitHub answered {status} for {path} in {tap}{said(answer, token)}, so it is unknown what the tap holds; "
            "re-run the failed job"
        )
    try:
        if answer["type"] != "file" or answer["encoding"] != "base64" or not re.fullmatch(r"[0-9a-f]{40,64}", answer["sha"]):
            raise ValueError
        # GitHub breaks the content into lines.
        return base64.b64decode(answer["content"]), answer["sha"]
    except (KeyError, TypeError, ValueError) as err:
        raise Refusal(f"GitHub's answer for {path} in {tap} is not a file with its content, so it is unknown what the tap holds") from err


def write_tap_file(request, tap, path, token, version, data, sha):
    """Commit `data` as the tap's file, replacing the blob `sha` when the tap has the file."""
    payload = {"message": f"crabcrop {version}", "content": base64.b64encode(data).decode("ascii")}
    if sha is not None:
        payload["sha"] = sha
    status, answer = github(request, "PUT", contents_path(tap, path), token, payload)
    if status in (200, 201):
        return
    settings = "(RELEASING.md, Repository settings), and re-run this job"
    no_write = f"the token may not write there: give it Contents read and write on {tap} {settings}"
    why = {
        401: f"GitHub does not take HOMEBREW_TAP_TOKEN: replace the secret {settings}",
        # GitHub also answers 403 while it limits a client's requests.
        403: f"{no_write}. If GitHub's words name a rate limit instead, the token is fine: wait, then re-run the failed job. "
        "If they name a rule on the tap's branch, change the rule (RELEASING.md, The tap's first formula)",
        404: no_write,
        409: "the file changed in the tap while this job ran, or a rule on the tap's branch refuses a direct commit: re-running "
        "the failed job gets past the first, and the second needs the rule changed (RELEASING.md, The tap's first formula)",
        422: "GitHub did not take the request, as when the file appeared in the tap while this job ran: re-run the failed job",
    }.get(status, "it is unknown whether the tap changed: re-run the failed job, which writes nothing twice")
    raise Refusal(f"GitHub answered {status} to the write of {path} in {tap}{said(answer, token)}: {why}")


def publish(version, tap=TAP, path=TAP_FORMULA, token="", request=http_request, wait=30, sleep=time.sleep, out=print):
    """Put release `version`'s crabcrop.rb in the tap unless that is not needed; True when this run wrote it."""
    if is_prerelease(version):
        out(f"{version} is a prerelease: not putting it in the tap, where it would become the version brew installs")
        return False
    release = numeric(version)
    if release is None:
        out(f"{version} carries build metadata: its release has no formula, so nothing goes to the tap")
        return False
    token = usable_token(token, tap)
    data = release_file(request, version, "crabcrop.rb")
    sums = release_file(request, version, "sha256.sum")
    problems = formula_problems(data.decode("utf-8", "replace"), sums.decode("utf-8", "replace"), version)
    if problems:
        raise Refusal(
            f"the crabcrop.rb of release v{version} does not describe that release, so the tap is left as it is: "
            + "; ".join(problems)
        )
    check_tap(request, tap, token)
    have, sha = tap_file(request, tap, path, token)
    if have == data:
        out(f"{tap} already has the crabcrop.rb of release v{version} as {path}; nothing to publish")
        return False
    if have is None:
        out(f"putting the crabcrop.rb of release v{version} in {tap} as {path}, a new file")
    else:
        current = formula_version(have.decode("utf-8", "replace"))
        if current is None:
            raise Refusal(
                f"cannot tell which release {path} in {tap} is for, so it is unknown whether v{version} would move the tap back; "
                "nothing was written (RELEASING.md, pipeline step 4)"
            )
        if current > release:
            raise Refusal(
                f"{tap} has {path} at {spelled(current)}, a newer release than {version}: the tap never moves back, so nothing was written"
            )
        if current == release:
            raise Refusal(
                f"{tap} has {path} at {version} already, but not with the bytes release v{version} carries: it was put or changed "
                "there by hand, and this job does not replace it (RELEASING.md, pipeline step 4)"
            )
        out(f"putting the crabcrop.rb of release v{version} in {tap} as {path}, in place of {spelled(current)}")
    write_tap_file(request, tap, path, token, version, data, sha)

    def read_back():
        try:
            return tap_file(request, tap, path, token)[0]
        except Refusal as err:
            # The write was taken, which the reason alone does not say.
            why = str(err).removesuffix("; re-run the failed job")
            raise Refusal(
                f"GitHub took the write of {path}, but {tap} could not be read back afterwards ({why}); "
                "re-run the failed job, which reads the tap again and writes only what is missing"
            ) from err

    deadline = time.monotonic() + wait
    while read_back() != data:
        if time.monotonic() >= deadline:
            raise Refusal(
                f"GitHub took the write of {path}, but {tap} has not shown those bytes within {wait} s; "
                "re-run the failed job, which reads the tap again and writes only what is missing"
            )
        sleep(POLL)
    out(f"{tap} has crabcrop {version} as {path}")
    return True


def fail(message):
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print(f"::error title=Homebrew tap publish::{message}")
    else:
        print(f"publish_homebrew_tap.py: {message}", file=sys.stderr)


def main(argv=None, **hooks):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--tag", required=True, help="the release tag, vX.Y.Z")
    parser.add_argument("--tap", default=TAP, help="the tap's repository (default %(default)s)")
    parser.add_argument("--path", default=TAP_FORMULA, help="the formula's path in the tap (default %(default)s)")
    parser.add_argument("--wait", type=int, default=30, help="seconds to wait for the tap to show the write")
    args = parser.parse_args(argv)
    match = TAG.fullmatch(args.tag)
    if not match or not REPOSITORY.fullmatch(args.tap) or not RUBY_FILE.fullmatch(args.path) or args.wait < 0:
        fail(
            f"usage: --tag must be vX.Y.Z (got {args.tag!r}), --tap a repository as OWNER/REPO (got {args.tap!r}) "
            f"and --path a formula file in it (got {args.path!r})"
        )
        return 2
    try:
        publish(match.group(1), args.tap, args.path, token=os.environ.get("HOMEBREW_TAP_TOKEN", ""), wait=args.wait, **hooks)
    except Refusal as err:
        fail(str(err))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
