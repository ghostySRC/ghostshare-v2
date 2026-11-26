# Contributing to ghostshare-v2

Contributions are welcome. Please keep changes focused, well-tested, and consistent with the existing codebase style.

## Development Setup

1. Install the latest stable Rust toolchain via [rustup](https://rustup.rs/).
2. Clone the repository:
   ```sh
   git clone https://github.com/ghostysrc/ghostshare-v2.git
   cd ghostshare-v2
   ```
3. Run formatting, linting, and tests before opening a pull request:
   ```sh
   cargo fmt --check
   cargo clippy -- -D warnings
   cargo test
   ```

## Commit Convention

Use conventional commit prefixes:
- `feat:` for new features
- `fix:` for bug fixes
- `docs:` for documentation updates
- `perf:` for performance improvements
- `ci:` for CI/CD workflow changes
- `test:` for test additions or updates
