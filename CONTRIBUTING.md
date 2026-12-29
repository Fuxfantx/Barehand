# Giving feedback on Barehand

Barehand is not currently accepting external pull requests. If you find a bug, please [open an issue](https://github.com/Fuxfantx/Barehand/issues). For security concerns, [contact a maintainer privately](SECURITY.md) instead.

## Reporting a bug

Tell us which version or commit you used, your Windows version and whether your PC is ARM64 or x64. Include the shortest steps you know to reproduce the problem, what you expected and what happened instead.

For a display or input problem, mention your display scaling and input device. A screenshot can help. Use sample text and remove private paths, messages and credentials before posting.

## Working on your own copy

You can fork Barehand and make changes under the [MIT license](LICENSE-MIT). The [crate map](docs/architecture.md) helps you find the code. See [Development](docs/development.md) for build instructions, isolated test data and local checks. The standard tests need neither a model account nor a signing key.

- Keep a bug fix and its regression test together. Avoid mixing in unrelated formatting or generated artwork.
- Keep domain code independent of Windows handles. Document ownership, lifetimes and failure paths wherever FFI is necessary.
- Prefer loopback fixtures and deterministic input sequences to live services or fixed sleep delays. Exercise cancellation and failure as well as success.
- Keep `Cargo.lock` in sync with dependency changes. Changes to a fork need a reason and a test in the [vendor notes](vendor/README-solidcraft.md). Do not reformat an entire vendored tree or generated table.
- Update both README languages for changes to setup or public commands, and the [relevant guide](docs/README.md) for changes to behavior or data formats.
- Review `git status --short` before committing. Keep private keys, signing containers, credentials, chat data and build outputs out of the repository.
