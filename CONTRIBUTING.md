# Contributing to ElyMalloc

Thank you for contributing to ElyMalloc, the Elysian Realm fork of mimalloc v3.7.2.

Public roadmap and tracking: [Elysian Realm Project #1](https://github.com/users/tyler274/projects/1)
and [ElyMalloc#3](https://github.com/tyler274/ElyMalloc/issues/3).

## Developer Certificate of Origin (DCO 1.1)

Every commit submitted in a pull request **must** include a `Signed-off-by:` trailer certifying the
[Developer Certificate of Origin 1.1](https://developercertificate.org/):

```sh
git commit -s -m "fix(core): describe change"
```

The `dco.yml` workflow fails closed on any PR commit missing a valid
`Signed-off-by: Name <email>` line.

To amend an existing branch:

```sh
git rebase -i --signoff main3
```

### Optional SSH Commit Signing (Bitwarden SSH Agent)

Contributors who want cryptographic commit signatures alongside DCO may configure Git SSH signing
with Bitwarden's SSH agent:

```sh
git config --global gpg.format ssh
git config --global user.signingkey "ssh-ed25519 <your-public-key>"
git config --global gpg.ssh.program ssh-keygen
git config --global commit.gpgsign true
```

## Pull Request Policy

- Branch from `main3` and open a pull request; direct pushes to `main3` are disallowed.
- Use Conventional Commit titles (`feat`, `fix`, `docs`, `refactor`, `test`, `ci`).
- Link the relevant public GitHub tracking issue (`Refs #3`).
- Preserve the `mimalloc` v3.7.2 C ABI and avoid expanding `unsafe` code without justification and
  verification (unit tests, Miri strict provenance, and Kani proofs where applicable).

## SemVer and Releases

- Crate versions follow [SemVer 2.0.0](https://semver.org/) and are checked monotonically against
  git tags by `scripts/check-semver.py` (`.github/workflows/semver-check.yml`).
- Publishing to crates.io is triggered strictly by published GitHub releases via
  `.github/workflows/release-publish.yml` using the `crates-io` GitHub environment and OIDC
  Trusted Publishing (with `CARGO_REGISTRY_TOKEN` secret fallback).

## Reporting Security Issues

Please see [SECURITY.md](SECURITY.md) before disclosing a vulnerability.
