# crabcrop Homebrew tap

The [Homebrew](https://brew.sh) formula for [crabcrop](https://github.com/dayvson/crabcrop), an on-demand image optimization service. It installs the prebuilt binary of the latest release.

## Install

```bash
brew install crabcrop/tap/crabcrop
```

Since Homebrew 6.0, a tap that is not Homebrew's own needs your trust before Homebrew loads a formula from it. The command above trusts this one formula, and at a terminal Homebrew asks first.

To install by the short name instead, tap and trust the formula first:

```bash
brew tap crabcrop/tap
brew trust --formula crabcrop/tap/crabcrop
brew install crabcrop
```

## Before you start the server

crabcrop takes its configuration from the environment, and the server will not start without `CRABCROP_SECRET`, a secret of at least 16 bytes:

```bash
export CRABCROP_SECRET="$(openssl rand -hex 32)"
crabcrop
```

The [crabcrop README](https://github.com/dayvson/crabcrop#readme) has the quickstart, and [Configuration](https://github.com/dayvson/crabcrop/blob/main/docs/configuration.md) lists every setting.

## Upgrade

```bash
brew update
brew upgrade crabcrop
```

## Uninstall

```bash
brew uninstall crabcrop
brew untap crabcrop/tap
```

Uninstalling also ends Homebrew's trust in the formula, so a later install by the short name needs the trust step again.

## What gets installed

- `crabcrop`, the server and its command-line tools in one binary, in `$(brew --prefix)/bin`.
- `THIRD-PARTY-NOTICES.md`, the license notices of the third-party code in the binary, in `$(brew --prefix)/share/doc/crabcrop/`.

crabcrop's own `LICENSE`, `README.md` and `CHANGELOG.md` are in the formula's directory, `$(brew --prefix crabcrop)`.

## Supported platforms

- macOS on arm64 (Apple silicon) and x86_64 (Intel).
- Linux with glibc on arm64 and x86_64. The release binaries are built on Ubuntu 22.04 and need glibc 2.35 or newer. With a system glibc older than 2.39, such as Ubuntu 22.04's, Homebrew also installs its own glibc and gcc with the first formula it installs, and its [Support Tiers](https://docs.brew.sh/Support-Tiers) page calls such a system Tier 2.

The formula compiles nothing, but it has no bottle, and Homebrew asks for developer tools before it installs such a formula: the Command Line Tools for Xcode (`xcode-select --install`) or Xcode on macOS, and a system C compiler on Linux ([Homebrew on Linux](https://docs.brew.sh/Homebrew-on-Linux#requirements)).

## The formula is generated

`Formula/crabcrop.rb` is not edited by hand. [`scripts/release_formula.py`](https://github.com/dayvson/crabcrop/blob/main/scripts/release_formula.py) in the crabcrop repository generates it from the checksums of a release's tarballs, and crabcrop's release workflow puts it here when the release is published. A prerelease gets no formula. A change made here is replaced by the next release, so change the generator instead, and report a problem with the formula in [crabcrop's issues](https://github.com/dayvson/crabcrop/issues).

`.github/workflows/tests.yml` runs Homebrew's own checks on every push to `main` and on every pull request: `brew style`, `brew readall` and `brew audit` for the tap, then `brew install` and `brew test` on macOS and Linux, on both architectures.
