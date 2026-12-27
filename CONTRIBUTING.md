# Contributing to AlB'DO

Thanks for looking. Issues and pull requests are welcome. This page says what
CI will check, so a pull request does not fail on something you could have
caught locally.

Security problems are the exception: do not open a public issue. See
[`SECURITY.md`](./SECURITY.md).

## Before you start

- For anything larger than a fix, open an issue first and describe the change.
  It saves you building something that will not be merged.
- [`legend.md`](./legend.md) is the map of the codebase: the tier decision, the
  dataflow from compile to serve, and what each folder controls.

## Toolchain

- Rust **stable**, 1.88 or newer. Tests and releases are built with stable.
- A **nightly** rustfmt for formatting. `rust-toolchain.toml` selects nightly
  because `rustfmt.toml` uses unstable options; CI pins `nightly-2026-10-19`.
- Linux needs `cmake` and `clang` for the TLS dependency (`ring`).

## The checks CI runs

Run these from the repository root before you open a pull request. They are the
commands in [`.github/workflows/ci.yml`](./.github/workflows/ci.yml).

```sh
cargo fmt --all -- --check
```

```sh
RUSTUP_TOOLCHAIN=stable cargo test -p dom-render-compiler --no-fail-fast
RUSTUP_TOOLCHAIN=stable cargo test -p albedo-server --no-fail-fast
```

Tests gate on Linux, Windows and macOS. CI also builds the release binary inside
Debian 12 and runs a deploy smoke test (`ship`, serve, send a form, restart, send another).

Clippy runs too, but it is **advisory** until existing lint debt is cleared:

```sh
cargo clippy -p dom-render-compiler -p albedo-server -p albedo-node --all-targets -- -D warnings
```

Do not add new warnings in the code you touch.

Formatting: run `rustfmt` on the files you changed rather than a global
`cargo fmt`. The unstable options mean a different nightly can rewrite files
you never opened, and a diff full of them is hard to review.

On Windows, building every test binary at once can exhaust memory. Run the two
crates separately, as above, and add `-j8` if it still struggles.

## Pull requests

- Branch from `main` and target `main`.
- One logical change per pull request. Keep refactors apart from behaviour
  changes.
- A behaviour change comes with a test that fails without it.
- Commit messages in the imperative: `Refuse a duplicate action name at build`.
- If the change is visible to users, update `README.md` in the same pull
  request.

## What ships

A release contains the `albedo` binary alone (`cargo build --release -p
albedo-server --bin albedo`). Two things exist only for development:

- **Developer tools**: the benchmark harness `albedo-bench` and the analysis CLI
  `dom-compiler` build only with `--features dev-tools`.
- **Test doubles**: a scripted HTTP transport and a hand-moved clock live behind the `test-support`
  feature. Dev-dependencies turn it on, so tests see them and release builds do
  not. Code outside `#[cfg(test)]` must not use them.

## Pre-commit hook (optional)

[`.hooks/pre-commit`](./.hooks/pre-commit) runs the format check and an
advisory clippy pass. Install it once after cloning:

```sh
git config core.hooksPath .hooks
chmod +x .hooks/pre-commit    # Linux and macOS
```

## Releases

A release is a tag. Maintainers bump `version` in the root `Cargo.toml` and push
`vX.Y.Z` with the same number, with `release-notes/vX.Y.Z.md` written: it is the
text of the release page. [`release.yml`](./.github/workflows/release.yml)
builds Windows x64, Linux x64 and arm64, and macOS Intel and Apple Silicon,
smoke-tests each binary, builds the MSI, pushes the runtime image to GHCR and
opens a **draft** release. Publishing it is a maintainer's decision.

## Licence

By contributing you agree that your contribution is released under the
[MIT License](./LICENSE.md).
