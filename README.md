# Vilicus

**Many agents. Many machines. One view.**

[![CI on main](https://github.com/drussilla/vilicus/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/drussilla/vilicus/actions/workflows/ci.yml)

Vilicus is a native Rust app for managing Claude Code, Codex CLI and shell sessions. Open a terminal on your
Windows, macOS or Linux desktop, close the window, and pick up the same session from another computer
or your phone over a LAN or VPN. An agent running inside Vilicus can start other agents,
follow their work and flag decisions that need you.

**[Downloads](https://github.com/drussilla/vilicus/releases/latest)** · [Mac setup](docs/installation.md#macos-desktop) · [Get started](#get-started) · [Ask a question](https://github.com/drussilla/vilicus/discussions)

**Contributors** · [Ivan Derevianko](https://github.com/drussilla) (maintainer) · [Dima Kalachniuk](https://github.com/DKalachniuk) ([macOS port](https://github.com/drussilla/vilicus/pull/40)) · [Borys Generalov](https://github.com/bgener) ([OpenTelemetry tracing](https://github.com/drussilla/vilicus/pull/37))

![Illustration of a desktop terminal, laptop and phone connected across a shared workspace](assets/vilicus-banner.jpg)

![Demo: four agents in two projects. One turns amber with a question, it is answered from a paired phone, and the agent finishes](assets/screenshots/demo.gif)

*An agent needs an answer, and gets it from a paired phone. The app is real; the agents are [scripted for the recording](docs/screenshots.md#remaking-the-demo-gif).*

| 2 agent integrations | 5 release targets | 9 Rust crates |
| --- | --- | --- |
| Claude Code and Codex CLI | Windows and macOS (x64 and ARM64), Linux x64 | Includes the desktop app, web gateway, terminal and MCP server |

![The Vilicus window: two projects in the sidebar with their sessions, and a live terminal running cargo test](assets/screenshots/desktop.png)

<p>
  <img src="assets/screenshots/phone-sessions.png" width="220" alt="The paired phone's session list: the same projects and sessions, running on Workstation">
  <img src="assets/screenshots/phone-terminal.png" width="220" alt="The same cargo test terminal opened on the phone, with a command field and Send">
</p>

*One session, two screens: the desktop window (top) and a paired phone (bottom) showing the same live `cargo test` terminal. Close the window and the sessions keep running; pick them up from the phone or another computer.*

## How does Vilicus compare with Orca?

Both tools run Claude Code and Codex and support remote sessions. The difference is how you organize the work.

- **Orca** gives each coding task its own Git worktree. If two agents are trying different fixes for the same bug, you can open both worktrees in Orca’s IDE, review each diff and choose what to commit. [Orca documentation](https://orca.dev/docs)
- **Vilicus** groups live terminals by project across your machines. On each machine, sessions for a project share its folder by default. You can leave Claude running on your workstation, close the window, and answer its next question from your laptop or a paired phone. [Projects and terminals](docs/projects-and-terminals.md)

## Get started

1. Download the [latest release](https://github.com/drussilla/vilicus/releases/latest) for your platform. On macOS, follow the [Mac setup notes](docs/installation.md#macos-desktop). Extract it to a folder you can write to, where it can stay, and run `vilicus.exe` (Windows) or `./vilicus` (Linux and macOS). To run agents, also install [Claude Code](https://code.claude.com/docs) or [Codex CLI](https://developers.openai.com/codex/cli/) on that computer.
2. Choose **+ Project** to set a working folder, then the project's **+** to start a Claude, Codex or shell session. Select its row to open the live terminal.
3. To see the same sessions elsewhere, [join another computer](docs/network.md#add-a-machine) or [pair your phone](docs/web-ui.md).

Windows may warn about an unknown publisher, because `vilicus.exe` isn't code-signed. You can [check the download](docs/installation.md#download) against the release's checksums first.

Prefer to build it yourself? Follow the [build instructions](CONTRIBUTING.md#getting-the-code-building).

**Before starting an agent**, review [agent permissions](docs/agents.md) and the [trust model](docs/security-model.md).
The first root controller starts with **Skip permissions** enabled. New agent sessions also default to this setting.
It lets agents run commands without approval and disables the Codex sandbox. Use a trusted project and network.

## Documentation

- [Installation, desktop settings and updates](docs/installation.md)
- [Machine network](docs/network.md) and [phone pairing and failover](docs/web-ui.md)
- [Projects and terminal controls](docs/projects-and-terminals.md)
- [Agent sessions, the feed and controllers](docs/agents.md), including the [Codex quick start](docs/agents.md#codex-quick-start)
- [Trust model: who can connect, what is stored, lost devices](docs/security-model.md)
- [Tested platforms](docs/platforms.md)
- [Build, test and benchmark Vilicus](docs/development.md)

## Run tests

After [setting up the build tools](CONTRIBUTING.md#getting-the-code-building), run
`cargo test --locked --workspace` from the repository root for the full default suite.
For just the tracing unit tests, run `cargo test --locked -p vilicus-helper --lib telemetry`.

On Windows, run the agent lifecycle test with two simulated Claude processes.
It checks a startup stall, recovery, successful delivery and a failed submission.
It needs no Docker or API keys.

```sh
cargo test --locked -p vilicus-helper --test telemetry agent_lifecycle
```

With Docker running, `otel_e2e` verifies exported spans through the Jaeger query API
and saves them to `target/otel-spans.json`. Testcontainers manages the temporary
instance. The test runs without a browser or Node.js.

```sh
cargo test --locked -p vilicus-helper --test telemetry otel_e2e -- --ignored --nocapture
```

## Enable OpenTelemetry tracing

Tracing is off by default. Quit Vilicus from the tray, then set `VILICUS_OTEL=1`
and point `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` at your OTLP/HTTP trace endpoint.
Use HTTPS for remote collectors. Vilicus disables tracing if the selected URL is
invalid or either OTLP header variable is set to a nonempty value over HTTP.
Redirects are disabled. `OTEL_SDK_DISABLED=true` overrides the opt-in.
Start the helper with `cargo run --locked -p vilicus -- background`.

While tracing is enabled, sessions do not inherit the shared or trace-specific OTLP
endpoint, headers, protocol, timeout or compression settings. Set these separately
in the project environment if an agent needs its own exporter. Other agent settings
such as `OTEL_SERVICE_NAME` still pass through.

<details>
<summary>Local example with Jaeger and Docker</summary>

```sh
docker run --rm -d --name vilicus-jaeger -p 127.0.0.1:4318:4318 -p 127.0.0.1:16686:16686 jaegertracing/jaeger:2.17.0
```

Use `http://127.0.0.1:4318/v1/traces` as the endpoint.
If your shell sets `HTTP_PROXY` or `ALL_PROXY` and you want a direct connection,
add `127.0.0.1` and `localhost` to `NO_PROXY`.
[Open Jaeger](http://127.0.0.1:16686) to view traces.
Run `docker stop vilicus-jaeger` when done.

</details>

Leave the helper running. Open Vilicus in another terminal with `cargo run --locked -p vilicus`
and start a session. In your trace viewer, filter by service `vilicus` and use
`vilicus.session.id` to follow the session across traces.

This Jaeger example shows a `fake_claude` delivery span under the hook that confirmed it.
[Capture the screenshots](docs/screenshots.md#opentelemetry-traces).

![Jaeger shows vilicus.message.delivered under vilicus.hook.apply with the agent and conversation ID](assets/screenshots/otel-trace.png)

To turn tracing off, stop the helper with Ctrl+C and restart Vilicus from a fresh
shell without `VILICUS_OTEL`. See [tracing details](docs/development.md#optional-opentelemetry-tracing)
for exported fields, privacy and how to inspect test traces.

## Contributing

Issues and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). For questions and
ideas, use [Discussions](https://github.com/drussilla/vilicus/discussions). Report security
problems privately, as described in [SECURITY.md](SECURITY.md).

## License

Vilicus is released under the [MIT License](LICENSE). The bundled [Cascadia font](assets/fonts/Cascadia-LICENSE.txt) and [xterm.js](crates/web/static/vendor/LICENSE) carry their own notices.
