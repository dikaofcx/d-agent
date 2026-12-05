# Contributing

D Agent is deliberately a small, single-binary Rust project. Contributions are welcome when they
keep the learning loop honest and the default test suite offline.

## Development

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo build --release --locked
```

Requirements: Rust 1.85+ and a C compiler. SQLite is bundled.

## Guidelines

- Keep provider-neutral behavior in the agent and provider modules; do not add vendor SDKs to the
  core just for one endpoint.
- New tools implement `Tool`, declare a toolset and `read_only()` correctly, and must not reach
  around `ToolContext`.
- Learning changes must preserve the restricted reviewer toolset and the frozen prompt contract.
- Add tests beside the module for logic and in `tests/cli.rs` for compiled-binary behavior.
- Never add a live API key, a real gateway token, a private endpoint or a personal path to the repo,
  tests, fixtures or docs.
- Update `README.md` and the relevant `docs/` page when behavior changes.

## Pull requests

Describe the user-visible change, the failure mode it fixes, and the tests run. Small, focused PRs
are easier to review than mixed refactors. If a feature is not complete, document the gap rather
than shipping a surface that only looks finished.

## Reporting issues

Use <https://github.com/dikaofcx/d-agent/issues>. Remove credentials, tokens, private URLs and
personal data from logs. For security issues, follow [SECURITY.md](SECURITY.md).
