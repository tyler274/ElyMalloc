# Governance

ElyMalloc is maintained as part of the Elysian Realm OS stack, derived from
[microsoft/mimalloc](https://github.com/microsoft/mimalloc).

## Maintainers

- Lead maintainer: [@tyler274](https://github.com/tyler274)

## Workflow and Branch Protection

- The default branch is `main3`.
- All changes enter `main3` through pull requests reviewed against CI checks (tests, SemVer 2.0.0,
  RustDocs, and DCO 1.1 `Signed-off-by:` verification).
- Upstream `microsoft/mimalloc` updates are tracked via `.github/workflows/upstream-sync.yml` and
  merged via pull request.

## Releases

- Releases follow SemVer 2.0.0 and are published from GitHub Releases through
  `.github/workflows/release-publish.yml` using the protected `crates-io` environment.
- Public release and milestone tracking lives on
  [Project #1](https://github.com/users/tyler274/projects/1).

## Code of Conduct

All participants are expected to follow [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
