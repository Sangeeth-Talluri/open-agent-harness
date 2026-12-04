# Packaging

How `oah` reaches each install channel. The one-line installers
(`install.sh` / `install.ps1`) and Cargo remain the primary
routes; this directory holds the package-manager drafts and
the container build.

## Docker

The `Dockerfile` at the repo root is a multi-stage build: a
Rust build stage, then a slim Debian runtime with the binary,
CA certificates, and git.

```bash
docker build -t oah .
docker run --rm -it oah --help
docker run --rm -it -v "$PWD:/work" -w /work \
  -e ANTHROPIC_API_KEY oah run "fix the failing test"
```

Run state (sessions, traces, artifacts, the Agent Graph) lives
under `/home/oah/.local/share/oah` in the container — mount a
volume there to keep it across runs.

## Homebrew (draft formula — one manual step left)

`homebrew/oah.rb` is a complete formula for the current
release, with the sha256 of each platform tarball taken from
the release's own `SHA256SUMS`. Homebrew taps are separate
repositories, and creating one is the one step that cannot
live in this repo:

```bash
# 1. Create the tap repo (empty, public):
gh repo create homebrew-oah --public

# 2. Clone it and copy the formula in:
git clone https://github.com/Sangeeth-Talluri/homebrew-oah
mkdir -p homebrew-oah/Formula
cp packaging/homebrew/oah.rb homebrew-oah/Formula/oah.rb
cd homebrew-oah && git add -A && git commit -m "oah 0.3.2" && git push
```

After that, anyone can install with:

```bash
brew install Sangeeth-Talluri/oah/oah
```

Per release: bump `version`, the three `url`s, and the three
`sha256`s (from the new release's `SHA256SUMS`) in both this
repo's draft and the tap.

## winget (draft manifests — not submitted)

`winget/` holds the three-file manifest set (version,
installer, locale) for the Windows zip, with the sha256 from
the release's `SHA256SUMS`. To submit:

1. Fork `microsoft/winget-pkgs`.
2. Copy the three files to
   `manifests/s/SangeethTalluri/Oah/0.3.2/` in the fork.
3. Validate on Windows: `winget validate --manifest <dir>`
   and, ideally, `winget install --manifest <dir>`.
4. Open the PR from the fork. (If the `SangeethTalluri.Oah`
   identifier is taken or renamed by the winget moderators,
   update `PackageIdentifier` in all three files to match.)

Nothing has been submitted anywhere yet; the manifests here
are the ready-to-file draft.
