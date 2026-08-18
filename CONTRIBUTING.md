# Contributing

Contributions are welcome through GitHub issues and pull requests.

Before submitting a change, run:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Keep changes focused, add tests for behavior changes, and document any user-facing CLI or API changes.

By contributing, you agree that your contribution is licensed under the GNU Affero General Public License v3.0 or later.
