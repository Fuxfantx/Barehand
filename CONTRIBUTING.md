# Contributing to Barehand

Start with the [user guide](docs/user-guide.md) to see how the feature is used, then the [crate map](docs/architecture.md) to find the code. Use a branch from the repository’s default branch. Keep a bug fix and its regression test together; avoid mixing in unrelated formatting or generated art.

## Run your change

Use Windows 11, the [pinned Rust toolchain](rust-toolchain.toml), MSVC and the Windows SDK. See [Development](docs/development.md) for target setup, isolated test data and optional device tests. Neither a model account nor a signing key is needed for the standard suite.

```powershell
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked -p egui -p winit --lib
```

Run these checks locally and include the commands and results in your pull request. There is no remote CI or GitHub release pipeline. If a change depends on input hardware, a terminal, GPU behavior or display scaling, say which setups you actually tested. Include a short reproduction and before/after screenshots for visible changes; use synthetic content and check for private paths, messages and credentials.

## Keep changes reviewable

- Keep domain code independent of Windows handles. Document ownership, lifetimes and failure paths wherever FFI is necessary.
- Prefer loopback fixtures and deterministic input sequences to live services or fixed sleep delays. Exercise cancellation and failure as well as success.
- Keep `Cargo.lock` in sync with dependency changes. Changes to a fork need a reason and a test in the [vendor notes](vendor/README-solidcraft.md). Do not reformat an entire vendored tree or generated table.
- Update both README languages for changes to setup or public commands, and the [relevant guide](docs/README.md) for changes to behavior or data formats.
- Review `git status --short` before committing. Keep private keys, signing containers, credentials, chat data and build outputs out of the repository. Report security issues [privately](SECURITY.md).
