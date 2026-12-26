# Platforms

What each release target has been checked on. **CI** builds and runs the test suite on every
pull request; **by hand** means someone ran a published build there and went through the
[manual checklist](development.md#checking-it-by-hand). Please add a row or a date when you
check a combination.

## Desktop

| Target | Download | CI | By hand | Notes |
| --- | --- | --- | --- | --- |
| Windows x64 | `vilicus-…-windows-x64.zip` | Build and tests (Windows Server 2022, MSVC) | 9 Dec 2026, development build (not the full checklist): projects, tasks, shell sessions and the live terminal in the `test-onboarding` window | Tray, automatic updates |
| Windows ARM64 | `vilicus-…-windows-arm64.zip` | **No** (built by the release workflow only) | Not recorded yet | Developed on Snapdragon X; tray, automatic updates |
| Linux x64 | `vilicus-…-linux-x64.tar.gz` | Build and tests (Ubuntu 24.04) | Not recorded yet | No tray and no automatic updates; Wayland and X11 |
| macOS ARM64 | Source build (`cargo build --locked --release -p vilicus`) | Build and tests (macOS 15, Apple Silicon) | Development build on Apple Silicon: desktop window, `test-onboarding`, projects, `zsh` sessions, helper restart reattach and embedded HTTPS web UI | No menu bar icon, signed bundle or automatic updates yet; Intel (`x86_64-apple-darwin`) cross-checked |

## Phone and browser (web UI)

| Browser | By hand | Notes |
| --- | --- | --- |
| iOS Safari | Not recorded yet | |
| Android Chrome | Not recorded yet | |
| Desktop browsers | 9 Dec 2026: headless Edge (Chromium) at a phone-sized viewport paired through the card link, listed the sessions and attached to a terminal, against a loopback gateway | Not a real phone; see [screenshots](screenshots.md) |

## Agent CLIs

| Agent | Versions checked | Notes |
| --- | --- | --- |
| Claude Code | 2.1.x (Windows) | Hooks: see [agents](agents.md) |
| Codex CLI | Not recorded yet | Needs hook trust, see the [Codex quick start](agents.md#codex-quick-start) |

## Combinations worth checking before a release

- A session survives a restart of the background part (Quit from the tray, open again) and the
  window reattaches to it.
- Two machines in one network see the same sessions and feed.
- Pairing a phone and opening the same terminal there.
- The ARM64 build starts and updates (CI doesn't cover it).
