# Development

Run `cargo build --locked --workspace` and `cargo test --locked --workspace` from the checkout.

## GitHub issue workflow

The maintainer's automated issue queue (claiming issues, worktrees, the claim and merge scripts)
is described in [maintainer automation](maintainers.md#github-issue-workflow). Contributors can
ignore it; see [CONTRIBUTING.md](../CONTRIBUTING.md).

## Testing first-run onboarding

Run `vilicus test-onboarding` from an installed build, or `cargo run --locked -p vilicus -- test-onboarding` from this checkout.
Each launch opens a fresh **Vilicus — Onboarding test** window. It uses the installed AI CLIs and your
usual provider sign-in. Its Vilicus settings, projects, sessions and controller belong to a temporary
directory. The helper listens on a private loopback port and runs without machine discovery or network membership.
Close the test window to end its sessions and discard its Vilicus data. Run the command again to repeat onboarding.
For project creation, choose a scratch project folder so any files the agent edits are test files too.
On Windows, first run `. .\scripts\dev-env.ps1` in PowerShell when using the project's MinGW toolchain.

## Continuous integration

For pushes and pull requests to `main`, [CI](../.github/workflows/ci.yml) builds, tests and
lints on GitHub-hosted Windows x64, Ubuntu x64 and macOS ARM64 machines. Each platform runs
`cargo nextest run --locked --workspace --test-threads 4 --no-fail-fast` in isolated test
processes, `cargo test --locked --workspace --doc` for doctests and
`cargo clippy --locked --workspace --all-targets -- -D warnings`. Separate Ubuntu jobs check
`cargo fmt --all --check` and dependencies against [`deny.toml`](../deny.toml) with cargo-deny.
The formatting job also tests the issue pickup, pull request merge and signing key scripts.

Each platform caches its compiled dependencies. Runs on `main` save the cache and pull requests
only read it. After a dependency update, runs start from the latest cache and compile what
changed. After a Rust update, they compile everything again until `main` saves a new cache.
Release archives are always built without a cache.

The [crate map and build notes](../CLAUDE.md) describe the workspace, and the [trust model](security-model.md) explains who can connect to what. Controller behavior across two real machines has a [manual checklist](#checking-it-by-hand).

## Building release archives

The **Checked release archives** GitHub Actions workflow builds Windows x64, Windows ARM64
and Linux x64, plus macOS ARM64 and x64. Run it manually to prepare preview archives.
For [offline Mac signing](signed-updates.md#macos), set the published build ID. A tag named
`build-YYYYMMDDTHHMMSSZ-<commit>` builds archives with that updater ID and the published
flag. The workflow checks that the tag identifies the checked-out commit. Each job stages the
checked executable and the three license notices and uploads its archive as a workflow artifact.
Use those archives for the release and generate the SHA-256 manifest from the final downloads.

For a local release build, use PowerShell 7 from a configured build environment:

```powershell
./scripts/release-binary.ps1
./scripts/release-binary.ps1 -Check ./path/to/unpacked/vilicus
```

The first command remaps Rust source paths and strips symbols, then scans the executable.
The second runs the same check independently, including on an extracted Windows `.exe`.
It checks for the build directories and common user-profile paths in UTF-8 and UTF-16LE.
The generic profile scan recognizes one public CI filename from LLVM-MinGW's prebuilt
ARM64 unwinder. The local builder's own directory checks always run first.
The Windows packaging script calls the same builder before replacing anything in `dist`.
If a native dependency embeds a path, fix its build flags or use a clean build directory
and rerun the check. [Release workflow](../.github/workflows/release-build.yml)

## Optional OpenTelemetry tracing

Tracing is off by default. Set `VILICUS_OTEL=1` before starting the helper.
See the README to [enable tracing](../README.md#enable-opentelemetry-tracing) or
[run the tests](../README.md#run-tests).

In your trace viewer, filter by service `vilicus` and follow a session with `vilicus.session.id`.

- Agent spans show `gen_ai.agent.name` and, when available, `gen_ai.conversation.id`.
- `vilicus.session.stuck` means startup timed out. It cannot detect a hang during a turn.
- `vilicus.message.failed` with `UnconfirmedDraft` means the agent never confirmed submission.

A zero batch delay, queue size or batch size disables tracing. An oversized queue
that cannot fit in the process address space also disables tracing. After an export
error, a successful response confirms the collector replied. Check the collector
for rejected spans if you need to verify ingestion.

Traces omit prompts, terminal output and credentials. Vilicus cannot see model calls or token usage.

The [end to end test](../README.md#run-tests) runs two `fake_claude` sessions on Windows.
On Linux it checks a diagnostic write. Both save spans to `target/otel-spans.json`.
[Playwright screenshots](screenshots.md#opentelemetry-traces) are optional.

## Terminal performance

Click the **Performance** bar chart in the desktop sidebar to inspect local responsiveness and memory
samples from the last 24 hours. **Copy for AI** prepares the displayed report for any agent.
Selecting a running managed Claude or Codex session also offers **Send to** for that session.

Run the release benchmarks from PowerShell in this checkout. The second command adds eight
CPU workers for the duration of each benchmark process.

```powershell
.\scripts\bench-terminal.ps1
.\scripts\bench-terminal.ps1 -CpuWorkers 8
```

The runner records median and p95 timings and the snapshot process's peak working set in
`.benchmarks/terminal-history.csv`. It shows the change from the previous run on the same
machine and Rust target with the same worker count. Use `-HistoryPath path\to\results.csv`
to keep a separate series. The [workloads and initial results](terminal-performance.md)
explain what each measurement covers.

## Checking it by hand

The controllers were tested with a fake `claude`; these checks need the real `claude` on real
machines, and the window, which was not launched during the work. Run them once after a build
reaches your machines. Use a project with a trusted folder for the first two (step 3 needs a
folder Claude does not trust yet), and a second machine of your network for step 12.

1. **Claude session, trusted folder.** A project's **+** (new session) with **Claude** in a trusted folder: the tree
   dot goes from grey to green. The form shows **Skip permissions** (ticked), **First prompt** and
   **Arguments**; on a machine without `controllers` it shows the command only. Type a prompt by
   hand and check that the dot goes violet while working and green when done.
2. **Queued messages.** Queue two messages for a session that is working: the header keeps its
   height and shows `<n> queued ▾`; the popup lists each message with **Drop**. They are typed
   in one at a time once the session is idle.
3. **Untrusted folder.** Start a Claude session in a folder Claude does not trust yet. After 60 seconds
   there is a needs-you in the feed, the window title says `Vilicus — 1 waiting for you`, the
   taskbar icon and the tray icon show a red `1` (white digit, `+` above 9) and the tray tooltip
   says `1 waiting for you`. One tray notification appears (clicking it opens the window on the
   feed); with several entries at once, check whether they come as separate toasts. With another
   window in front, the taskbar button flashes, also while the window is minimized. The entry
   has no reply field, only **Dismiss** and the session's label, which opens it. Answer the
   trust question in the session: the entry and the count clear.
4. **The feed.** The sidebar has `Feed (n)`; the pane shows NEEDS YOU, SUMMARIES, TODAY and
   EARLIER, chips, a reply field with **Send** and **Dismiss**, **Copy** on summaries and `↗`
   links (http and https only).
5. **Controller settings.** The project's `Controller` row is first, with the notes `no summary
   today` or `gave up` when they apply. Its form's **Controller** tab has **Run the controller**, **Machine**
   (a machine that is offline now shows `(offline)`), **Instructions**, **Summary time** and
   **Summary now**. **Root controller** under **Feed** shows **Set up…** until it is set up, then
   its state mark; its menu has **Edit…**, **Rename session…** and **Turn off**; its dialog can't be saved without a
   usable machine.
6. **A project controller works.** Turn the controller **On**: it starts. Ask it (its
   instructions, or by typing into it) to send a two-line message to a worker: it arrives in the
   worker as one two-line prompt. When the worker finishes, the finish is reported to the
   controller.
7. **A needs-you from the controller.** Make the controller raise one. Reply from the window
   (**Send**): the reply is typed into the controller, and the entry is marked answered.
8. **Pause.** During a controller's turn press **Pause controllers** (feed header): the controller
   is interrupted, the feed shows `Controllers are paused`, and the tray menu says **Resume
   controllers**. **Resume controllers** continues it. A quick **Pause**, **Resume**, **Pause**
   sends no second Esc (Claude Code's rewind selector doesn't open): none within 2 seconds, nor
   until the controller has left working.
9. **After the pause's Esc.** An Esc fires no Stop, but Claude Code notes it in its transcript:
   the controller shows `·` within a few seconds. Still paused, press **Summary now**
   on the project: its header shows `1 queued`, and nothing is typed. After **Resume** the
   summary prompt is typed in.
10. **Summary time.** Set the project's **Summary time** 2 minutes ahead (on a weekday): the
    prompt comes, and the summary shows in the feed under SUMMARIES with **Copy**.
11. **Summary now.** **Summary now** asks for a summary at once, the same way.
12. **Two machines.** With a second machine in the network, the feed and the waiting-for-you
    count match in both windows, and the tray notification appears once on each machine.
13. **Restart.** Quit Vilicus from the tray and open it again: Claude sessions are back with the
    same states, and an open needs-you is still in the feed.
14. **Restart under a running controller.** With a controller running, quit the background part
    from the tray and start Vilicus again. In the controller run `/mcp`, choose `vilicus` and
    **Reconnect**, then ask it to list its sessions: its tools work again.

### Dropping files

This needs a real window and a second computer of the network.

1. Show a session of the other computer and drag two files from the file manager over the window:
   the pane names that computer and the project. Drop them: the card shows progress, then both
   paths, which are typed into the session without Enter and are on the clipboard. The files are
   in `upload/<session name>/` of the project there, and `git status` doesn't list them.
2. Drop a large file and switch to another session: its path is typed into the first one. Drop it
   again and press **Cancel**: nothing of it stays there.
3. Drop a file on a session of this computer: its own path is typed, and no file is copied.
4. Drop an image on a Claude session of the other computer: Claude can read it.
