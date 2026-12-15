# Packaging

## Release builds

`.github/workflows/release.yml` builds `bird` and `birdd` for macOS arm64 and
x86_64 (`packaging/package.sh`), runs the tests on arm64, and makes for each
platform `birdd-VERSION-PLATFORM.tar.gz` and its `.sha256`, plus `SHA256SUMS`
and the rendered Homebrew formula `birdd.rb`.

- A manual run (Actions > Release > Run workflow, or
  `gh workflow run release.yml`) or a pull request that changes the workflow or
  `packaging/` builds everything and keeps it as the `release` workflow
  artifact. Nothing is published. The version is `CARGO_VERSION-dev.SHA`.
- Pushing a tag `vX.Y.Z` (it must equal `version` in `Cargo.toml`) does the
  same and then creates the GitHub Release `vX.Y.Z` with those files.

There is no Linux build: birdd uses Darwin-only APIs.

To cut a release: bump `version` in `Cargo.toml` (and `Cargo.lock`), merge,
then `git tag vX.Y.Z && git push origin vX.Y.Z` from an up-to-date `main`.

## Homebrew tap

`packaging/homebrew/birdd.rb` is the formula template, with zero checksums.
`packaging/homebrew/render-formula.sh VERSION DIST_DIR` prints it with the
version and the checksums from a release's `.sha256` files; the release
workflow does this and attaches `birdd.rb` to the release.

Publish it once per release, in the tap repository `dajovel/homebrew-tap`
(create it once on GitHub; a tap is an ordinary repository whose name starts
with `homebrew-`):

```sh
gh repo clone dajovel/homebrew-tap && cd homebrew-tap
mkdir -p Formula
gh release download vX.Y.Z --repo dajovel/birdd --pattern birdd.rb --dir Formula --clobber
git add Formula/birdd.rb && git commit -m "birdd X.Y.Z" && git push
brew update && brew install dajovel/tap/birdd   # or brew upgrade
brew test dajovel/tap/birdd && brew audit --strict dajovel/tap/birdd
```

Users then install with `brew install dajovel/tap/birdd`.
