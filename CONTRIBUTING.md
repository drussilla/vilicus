# Contributing to Vilicus

Thanks for helping. Bug reports, fixes and small features are welcome. For anything larger,
open an issue first so we can agree on the approach before you spend time on it. Report
security problems privately, see [SECURITY.md](SECURITY.md).

## Getting the code building

Vilicus is a pure-Rust workspace (stable Rust, edition 2024); there are no C/C++ dependencies.

**Linux (Ubuntu/Debian):**

```sh
sudo apt-get install -y libwayland-dev libxkbcommon-dev libudev-dev pkg-config
cargo build --locked --workspace
cargo run -p vilicus
```

**macOS (Apple Silicon and Intel):** install the Xcode Command Line Tools (`xcode-select --install`)
and Rust with `rustup`, then build and run:

```sh
cargo build --locked --workspace
cargo run -p vilicus
```

**Windows x64:** install Rust with `rustup` (MSVC toolchain) and Visual Studio Build Tools with
the C++ workload, which is what CI uses. Then run the same `cargo` commands.

**Windows ARM64**, or Windows without Visual Studio: see
[the toolchain notes](CLAUDE.md#toolchain-windows). In PowerShell, dot-source
`.\scripts\dev-env.ps1` before running cargo; it picks the right toolchain for the machine.

## Before you open a pull request

Run what CI runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

CI builds, tests and lints on GitHub-hosted Windows x64, Linux x64 and macOS ARM64 runners.
Mention in the pull request which system you tested on.

Tests must never touch your real profile: they use scratch names for pipes, mutexes and
registry keys, temp folders for settings, and the fake agent (`fake_claude`) instead of a real
`claude`. To try first-run onboarding without touching your setup, run
`cargo run --locked -p vilicus -- test-onboarding`. More in [development](docs/development.md).

## Finding your way around

- [CLAUDE.md](CLAUDE.md) has the crate map, the gotchas found while building it, and the
  **frozen cross-version contracts** (the host channel, the secure wire format, the update
  files, the controllers' wire names). Builds of different ages talk to each other, so those
  must stay compatible: only add, never rename or remove.
- The user docs in [docs/](docs) describe the behaviour your change should keep (or update).
- [Trust model](docs/security-model.md): changes to authentication, the network, updates or the
  web gateway need extra care and a note in the pull request.

## Pull requests

- One change per pull request, with a description of what changed and how you tested it.
- Update the user docs when behaviour changes.
- Agents are welcome as tools; you're responsible for what they submit. [AGENTS.md](AGENTS.md)
  has notes for them. The maintainer's own issue automation
  ([maintainer automation](docs/maintainers.md)) doesn't apply to contributors.

By contributing you agree that your contribution is licensed under the [MIT License](LICENSE).
