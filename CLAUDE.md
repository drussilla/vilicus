# Vilicus

A cross-platform Rust desktop app (Windows and Linux; phones through a built-in HTTPS web
gateway) to manage AI agent sessions — Claude Code, Codex CLI and shells — running on the local
machine and on remote machines. You see each session's live console output and can type into it.

## Status

**Implemented, as one `vilicus.exe`** (Windows ARM64 and x64; `vilicus` on Linux x64): the egui
window, a background part with a tray icon that serves the sessions, and a small CLI. The
`vilicus-web` gateway in `crates/web` provides phone access over HTTPS, built into the same
executable. See the [phone pairing guide](docs/web-ui.md), the [trust model](docs/security-model.md)
and the [user docs](README.md#documentation).

**Projects and tasks implemented** (user docs: [projects and terminals](docs/projects-and-terminals.md)):
projects live on each helper (`projects.toml`), sessions carry a project label and an optional name, the app
shows the merged project → session tree with "+ Project", "+" (new session), "Rename session…",
colours, "Load direnv", a foldable rail, and a project-colour stripe on the
header; the shown session is resized after local grid changes. Helpers without the `projects`
feature keep working (their sessions show under "Other sessions", with an update note).

**Machine network implemented** (user docs: [the network](docs/network.md)):
machines find each other (UDP discovery), join by asking and comparing a code, link to each other
over encrypted connections, relay windows' connections over a link (office/home), and the window
lists the network's members. Manual check still to do on real machines (two on the LAN, the
office laptop over the VPN with a home window).

**Controllers implemented** (user docs: [agents](docs/agents.md);
manual check on real machines still to do, see the [manual checklist](docs/development.md#checking-it-by-hand)): a project's "+" (new session) can
start a Claude Code session with Vilicus's hooks; each reports its state (`○` starting, `·` idle,
`◐` working, `⚠` waiting or stuck, `–` ended) and the window types queued messages into idle
sessions. The feed (`feed.json` on each helper) holds "needs you" entries, summaries and
Vilicus's own notes; open ones reach every member and show as the waiting-for-you count (window
title, taskbar badge, tray badge, tooltip, notification). A project controller (and a root
controller) is a Claude session the helper starts with `vilicus mcp` tools; it is told when its
workers finish, and gives a daily summary. Pause (feed header, tray) interrupts controllers and
holds what is typed into them until Resume.

### Crate map (`crates/`, workspace root `Cargo.toml`)

Codex workers and controllers share the managed-session records, hook pipe, spool, feed and delivery code with Claude. `helper/src/codex.rs` builds the interactive CLI launch arguments and interprets Codex lifecycle events. `codex_sessions` and `codex_controllers` negotiate the worker and controller features independently. The [Codex quick start](docs/agents.md#codex-quick-start) includes the hook trust steps.

| Crate (package) | What it is |
|---|---|
| `build` (`vilicus-build`) | build ids and the published mark, stamped into the exe at compile time (`build.rs`, from `VILICUS_BUILD`/`VILICUS_PUBLISHED`); `current()` for this exe, `read_file` for the stamp and PE processor type of any exe file |
| `protocol` (`vilicus-protocol`) | WebSocket message types, protocol version 1, `Uuid`; the network's types too (`PeerMsg` between background parts, join requests, `Relay`, `STREAM_CREDIT`); `files` (safe names, folders that are no links and numbered names, for files that one computer sends another) |
| `secure` (`vilicus-secure`) | the encrypted transport between machines: Noise handshake inside a WebSocket (member mode with the network key, join mode with the six-digit code), then text messages sealed into Binary frames (up to 16 MiB); `NetworkKey` (its `Debug` never shows the bytes); UI-free; the wire format is frozen, see Gotchas |
| `term` (`vilicus-term`) | `vt100` screen model (`Screen`), run-based drawing helpers, key encoding, `text` (text, words, lines and links off the shown screen); UI-free |
| `helper` (`vilicus-helper`, lib plus a test-only bin `fake_claude`) | per-machine server (the "background part"): sessions in ConPTY, token auth, desktop-state polling, logon autostart, log; modules `busy` (shell activity from Windows job notifications), `power` (keeps Windows from throttling the background part and the sessions' processes), `cli` (`vilicus background/token/install/uninstall` plus hidden `spawn-background`, `session-host` and `spawn-host`, run by `vilicus.exe` whenever it has arguments), `config` (`helper.toml`: token, `listen`, `shell`, `direnv`, `direnv_bash`), `projects` (`projects.toml` store and validation), `direnv` (runs `direnv export json` with a timeout; the environment changes), `autostart` (Run entry, `LogonChoice` marker, migration, detached starts), `tray` (tray icon, menu, notification, `close_window`; Quit keeps sessions, "End all sessions…" ends them), `channel` (per-user named pipe `\\.\pipe\vilicus-hosts-<SID>-<logon session>`, DACL for the user only; frames = u32 LE length + JSON; version-1 messages frozen, unknown types ignored; the host command line `--id`/`--pipe`/`--markers`, `pid <n>` and the stdin release are frozen too, see Session hosts), `host` (`host::run`: the session-host logic), `hosts` (registry serving the pipe, launching hosts, markers, start-up wait), `link` (`HostLink`, one per session, used by `Hub` and `server.rs`), `signal` (named events between window and background), `icon` (the app icon as RGBA), `instance` (named mutexes), `update` (checks GitHub Releases and verifies signed downloads, the failed list `%APPDATA%\vilicus\update-failed.toml`, the quiet moment, `put_in_place`/`put_back`, `clean_dir`), `watch` (the hidden `update-watch` subcommand: starts the new background part, waits for `Signal::Up`, 10-minute trial, rollback); hidden `build-info [FILE]` prints a build's id, published mark and processor type; the machine network: `network` (membership state and `network.toml`: machine id, network id, key, `was_member`, members with their seen addresses, `[[left]]` tombstones), `discovery` (UDP on the listen port, answers only when asked), `links` (one encrypted link per reachable member, member lists and addresses kept in sync, `Linked` gossip), `join` (ask to join, approve, both sides confirm the code), `relay` (relaying windows' connections over links); files: `terminal_file` (one open file per connection, sent or received) and `upload` (receives into `upload/<session name>/` of the session's project folder); `tray` also has Reset network…, the join-request notification, the waiting-for-you badge and Pause/Resume controllers; Claude sessions and controllers: `hook` (the hook pipe `\\.\pipe\vilicus-hooks-<SID>-<logon session>`, its frames and acks, the spool, `vilicus hook`), `claude` (session records and states, the hooks file, the claude command line, the process watch), `skill` (the skill that explains the MCP tools to managed agents), `deliver` (the delivery thread: types queued messages into idle sessions), `feed` (`feed.json`), `controllers` (settings in `controllers.toml`, claims, Pause; submodules `supervisor` and `allowances`), `clock` (the time controllers see; a test clock in tests); the test-only bin `fake_claude` (`src/bin/fake_claude.rs`) is never shipped (`build-release.ps1` builds `-p vilicus` only) |
| `release` (`vilicus-release`, lib plus the publisher's bin `vilicus-release`) | signed release manifests (`vilicus-release.json`): the format, Ed25519 signing and verification, the publisher keys compiled in from `publisher-keys.txt`, `testing` keys for tests; the bin makes keys, signs a build's files and verifies a manifest (never shipped); UI-free |
| `mcp` (`vilicus-mcp`) | `vilicus mcp --project <name> \| --root`, the controllers' stdio MCP server, dispatched first in `main.rs`: `rpc` (JSON-RPC), `tools` (`project` and `root`: tools split by role), `reports` (a controller's report loop: what its workers did, typed into it through this computer's background part); logs in as a window of this computer; UI-free |
| `client` (`vilicus-client`) | UI-free connection manager: one task per machine, auth (token, or the network key over `secure`, or relayed over this computer's background part: `connection`), reconnect with backoff, re-attach, a `Screen` per attached session, the network state and requests; `machines` (`MachineList`: this computer, the members, the extras; shared by the window and `vilicus mcp`); `download` and `upload` (files of a session, each transfer on a connection of its own; `transfer` has the two ends of one, which the web gateway uses too) |
| `app` (`vilicus`) | egui app: `config` (machines.toml: the extra machines; `local_machine` is machine 0, from helper.toml; the machine list is `app::desired_machines`: this computer, the network's members, the extras; an extra whose address a member is known at, or whose last-seen id is a member's, is that member and not listed), `tree` (the merged project → session `Tree` and `MachineView` copies, the colour `PALETTE`; pure), `sidebar` (the tree, the new-session form, machines section, and the folded rail), `dialog` (the shared look of Settings and the forms: cards, switches, fields, tabs, and a dialog whose title, tabs and buttons stay while its body scrolls), `project_form` (the "+ Project" form and Edit's General tab, one Save for all tabs (`plan`), Remove question, the "Rename session…" field), `autofit` (resizes the shown session once local grid changes settle), `header` (title, colour stripe, size and status), `idle_restart` (when an unused window restarts itself into a newer build, and how the new one opens), `terminal` pane (draws the screen, keys, wheel, select and copy, Ctrl+click links and files), `path_copy` (Ctrl+Shift+click on a file: copies its full path, looked up by the session's machine, and shows it), `downloads` and `uploads` (the cards of files opened from another computer, and of files dropped on the shown session: uploaded, their paths copied and typed in), `theme`, `app` (layout, persistence) |

The app persists through eframe (`%APPDATA%\vilicus\data\app.ron`): window geometry, the
selected session (`"selected"`: machine name + session id, applied once the machine lists it)
and the New session form per machine name (`"forms"`). Per-computer view preferences:
`"rail_folded"` (the sidebar is folded to the 44 px rail), `"collapsed_projects"` (keys of the
folded projects) and `"task_commands"` (the last command per project key). The drawing code
works on copies (`Tree`, `MachineView`) and never takes the client's lock.

### Scripts

- `scripts\dev-env.ps1` — dot-source it in PowerShell before any cargo command: puts cargo
  and LLVM-MinGW on `PATH`, selects the right toolchain for the machine and removes
  `NO_COLOR`.
- `scripts\build-release.ps1` — release builds of the one `vilicus.exe` (the only exe) into
  `dist\arm64\` and `dist\x64\` (`dist\` is git-ignored; a locked exe is renamed aside, see Gotchas), prints its PE machine per arch. On ARM64 it adds the
  `x86_64-pc-windows-gnullvm` target and cross-builds x64 with LLVM-MinGW's
  `x86_64-w64-mingw32-clang` as the linker (set through an env var in the script).

### Working on it

For GitHub issues, create or resume the issue's dedicated worktree before editing.
Follow the [repository agent instructions](AGENTS.md) for the branch and pull request workflow.

Use the PowerShell tool / a real PowerShell, never `powershell.exe` launched from Bash (that
one is x64 under emulation and silently builds with the x64 toolchain). `cargo test
--workspace`, `cargo clippy --workspace --all-targets -- -D warnings` (CI fails on any warning) and `cargo fmt` before every commit
(needs the `rustfmt` and `clippy` rustup components on the gnullvm toolchain). A first
release build of the app takes ~1 min (ARM64 native).

### Gotchas found while implementing

- **ConPTY `ESC[6n`:** the helper answers it (`ESC[{row};{col}R`, 1-based) or the shell never
  starts; clients never answer queries.
- **Environment inherited from Claude Code:** a helper (or app) started from inside Claude Code
  inherits `NO_COLOR=1` and that session's markers (`CLAUDECODE`, `CLAUDE_PID`,
  `CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_CHILD_*`, `CLAUDE_CODE_MESSAGING_*`, …); `claude` checks
  `CLAUDECODE` / `CLAUDE_CODE_CHILD_SESSION` to decide it is nested. `Session::spawn` and
  `autostart::detached_command` (the background start-up) strip only those markers and `VILICUS_TOKEN` — Claude Code
  *settings* such as `CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_GIT_BASH_PATH` pass through
  (sessions also lose `VILICUS_DETACHED`; exact list in `helper/src/child_env.rs`;
  portable-pty's `CommandBuilder` starts from the full process + registry environment, so
  anything not removed reaches every session). `NO_COLOR` is passed on (sessions show no
  colours): for realistic tests start the helper without it.
- **Projects over the wire:** `projects` and `ok` go only to clients that announced
  `features: ["projects"]` in `auth` (an old app reports unknown message types as errors);
  `auth_ok` always lists the helper's `features`. `spawn`, `set_project`, `remove_project` and
  `set_task` echo the optional `request` id in `spawned`/`error`/`ok`; without an id a success
  is silent. Spawns the helper refuses (`hub::Refused`: unknown project, a bad name;
  `hub::DirenvFailed`) reach the client verbatim; other spawn failures keep the `spawn failed: `
  prefix. A direnv failure's `error` also carries `direnv: true` (older clients ignore it): the
  window then offers the same spawn with `without_direnv`. Only that manual start sets it: it is
  never saved, and restores, schedules, controllers and `vilicus mcp` follow the project's
  setting and stop at the failure. A spawn is
  answered from its own task (direnv may take its whole timeout), so its `spawned`/`error` can
  come after the answers to later requests.
- **A session's name is its `task` label:** tasks as a level between project and session are gone
  from the window and the agent tools, but the wire, the saved files and older builds keep the
  word (`SessionInfo.task`, `set_task`, `ScheduleTarget::NewSession.task`, a feed entry's `task`,
  the caps' keys). `.` (`UNNAMED_SESSION`) stands for "no name": every older helper accepts it.
  Read a label only through `session_name` / `SessionInfo::name`. The MCP tools take and give
  `name`, and still take and give `task`. Names repeat, so find a session by its id, and a
  controller by its role (`tree::is_controller`, `ControllerInfo.session`), never by its label:
  both can be renamed. A restarted controller takes the name of the one before it.
- **Missing project folders:** a `set_project` whose folder is a full path that doesn't exist
  is answered `folder_missing` (nothing stored) only for a client that announced
  `project_folders` and gave a request id; every other client keeps getting `Folder not found:
  …` (the helper echoes `project_folders` in `auth_ok` only when announced). `create_folder:
  true` makes `Projects::store` run `create_dir_all` after every other check (name, colour, full
  path, duplicate name, a refused rename), so a refused save creates nothing; a
  path that is a file is still `Folder not found`. The window sends it only for the exact path
  a machine reported missing; the controllers' MCP tools never do.
- **direnv on Windows:** Git Bash renames `Path`, `SystemRoot`, `ComSpec`, `windir`,
  `SystemDrive`, `ProgramFiles` and `CommonProgramFiles` to capitals, and direnv (comparing names
  exactly) prints a set for the new spelling and a removal for the old. `parse_export` drops a
  removal whose name is set in another case; without that, `apply` (case-insensitive) would
  delete `PATH` and `SystemRoot` from the session. direnv also needs `HOME`, which Windows
  doesn't set: `Direnv::run` passes `HOME` = `USERPROFILE` when it's missing. Bash on a default
  PATH is the WSL launcher (System32), hence `direnv_bash`.
- **direnv and background processes:** an `.envrc` that leaves a background process holding
  direnv's pipes costs each project spawn the 2 s grace (`PIPE_GRACE` in `direnv.rs`), and two
  reader threads stay blocked until that process exits.
- **Session environments are Unicode only:** they are built from `iter_full_env_as_str`
  (`Session::spawn`, `direnv::base_env`), so variables whose name or value isn't valid Unicode
  are dropped.
- **Tests and direnv:** tests point `HubConfig.direnv` at a fake `.cmd` direnv
  (`tests/common::fake_direnv`, ASCII only: cmd echoes in the console code page) and keep the
  projects in memory (`projects_file: None`); never the real `%APPDATA%\vilicus`. The test that
  sets `DIRENV_DIFF` (`tests/direnv_inherited.rs`) is its own binary because it changes the
  process environment.
- **Listen address at logon:** a VPN address may not exist yet when the Run key starts the
  helper. `background` starts the hub and desktop monitor first, then `server::listen` retries
  `AddrNotAvailable` / `AddrInUse` every 5 s (logged at most every 5 minutes); other bind
  errors still exit.
- **One exe, named objects:** `vilicus.exe` with arguments is the helper CLI; without, the
  window. Per-user `Local\` objects keep one of each: mutexes `VilicusHelper` (any background
  part, old or new), `VilicusBackground` (new only), `VilicusWindow`; events `VilicusShowWindow`,
  `VilicusWindowClosed`, `VilicusQuit`. The `Local\VilicusBackground` lock proves a new-style
  background part runs, not that its tray icon is visible. The probes (`is_running`,
  `background_running`) only open a mutex (`OpenMutexW`), never create it.
- **Options and the logon entry:** the Run value is always the plain `"<exe>" background`;
  `listen` and `shell` live in `helper.toml` (each from its flag, else `helper.toml`, else the
  default), written by `install --listen/--shell` and by migrating an old `VilicusHelper`
  entry (which never overwrites keys already set). Edits keep the rest of the file and replace
  it atomically. The window's first run is "no `LogonChoice` marker in
  `HKCU\Software\Vilicus`", not "no helper.toml". `run` is a hidden alias of `background` (the
  old entry says `run`), and the background part migrates an old entry itself (never
  installs one).
- **Starting the background part:** the window and `install` run the hidden `vilicus
  spawn-background`, which starts `background` (out of the job when the
  job allows it) and exits, so the background part is no child of the window. cargo's
  kill-on-close job denies breaking away: under `cargo run` it still dies with cargo.
- **Signals reach the window through `eframe::App::logic()`:** it runs every tick, also while the
  window is hidden; a waiter thread sets flags and calls `request_repaint`. `Waiter::wait(None)`
  returning `None` is a failure, not a timeout. A minimized window gets only these logic
  passes (egui's `run_logic`): `i.viewport()` is fresh there, but `i.time` and `i.focused`
  keep the last drawn frame's values. Time anything in `logic()` on a steady clock
  (`App::clock`), never on `i.time`.
- **Session activity on the wire:** the frozen version-1 host channel carries the current
  `HostInfo.busy` in hello/started and changes in `HostMsg::Busy`. The session list carries
  `SessionInfo.busy`. An absent field means the host has no activity information.
- **Session list on the wire:**
  - The background part reports Claude Code's working spinner as a steady `◐`
    (`link::steady_title`: `◑`, `◒` or `◓` followed by a space become `◐`).
  - A spinner tick changes nothing and publishes nothing.
  - This is done there, not in the host: hosts keep running older exes after an update.
  - Clients that announce `session_updates` (echoed in `auth_ok`) get the hello's full
    `sessions`, then only `session_updates { changed, gone }`: whole sessions, matched by
    id.
  - The push task also answers their `list` in full, so every list message to them comes
    from one task, in order. Others get full lists as before.
  - The helper waits for a list refresh after a successful spawn and sends any list changes
    before the `spawned` reply. With `session_updates`, the reply alone never adds a sidebar entry.
  - The client keeps the helper's own list (`Link.listed`) and runs `on_sessions` on a
    patched copy.
  - A window minimized for 30 s (`minimized::KEEP_VIEWING`, checked in `logic()` on
    `App::clock`) detaches its shown session, so no output reaches it.
  - On restore it attaches again like a new selection: a fresh snapshot, and the pane's
    size if nobody else views the session.
  - While detached it doesn't hold the session's size.
- **Busy (working/done):** the helper's `busy` module watches each session shell in its own
  Windows job. A live direct child means working after a one-second hold. PowerShell cmdlets
  and script steps running inside the shell show as done. Programs can break away from the
  job and stop being observed. Closing the job leaves its processes running.
- **Power throttling:** Windows' power-saving modes throttle windowless processes, and every
  process of a session is one: on one laptop, sessions ran 10–20× slower.
  - The opt-out (`power`: `ProcessPowerThrottling` with `EXECUTION_SPEED` controlled and
    clear, Windows' "HighQoS") is per process and not inherited.
  - So `cli` opts out the background part and each session host.
  - `session.rs` opts out the shell and the pseudo console's host.
  - `busy.rs` opts out every process the session's job reports (`JOB_OBJECT_MSG_NEW_PROCESS`).
  - Programs that break away from the job aren't covered.
  - Sessions started by an older host change only once restarted.
  - Windows before 11 22H2 (build 22621) takes the setting but can't report it:
    `GetProcessInformation` refuses `ProcessPowerThrottling` with error 87. That includes
    Windows Server 2022, CI's runner. There the tests' read-back (`power::throttling`) is
    `None` and only the setting is checked. From build 22621 on, a refusal fails the tests.
- **Session hosts:** every session runs in its own `vilicus.exe session-host` process, so
  restarting the background part keeps sessions (Quit keeps them; Ctrl+C on a console
  `background` keeps them; "End all sessions…" ends them). Hidden `spawn-host` starts a host out
  of the caller's job when allowed, makes its own std handles non-inheritable, prints `pid <n>` and
  holds the host's handle until its stdin closes (so the background part always has a handle: no
  pid-reuse gap). Neither writes `helper.log` (no `log::init`): hosts log through the channel. The
  first switch to this version still ends sessions (they live inside the old background part).
  Frozen cross-version contract, like channel version 1: after a rebuild an old background part
  starts hosts from the new exe, so the `spawn-host`/`session-host` arguments (`--id`, `--pipe`,
  `--markers`), the `pid <n>` line and the stdin release must stay compatible.
- **Build stamp:** `vilicus-build` reads `VILICUS_BUILD` (and `VILICUS_PUBLISHED`) at compile time;
  `build.rs` has `rerun-if-env-changed`, so cargo rebuilds when they change. Without
  `VILICUS_BUILD` (plain `cargo build/run`, every test) an exe has no build id: the updater
  skips checks and never replaces it. The stamp stays linked into the exe only because `vilicus_build::current()` is reachable (via
  `build-info` and the helper's `auth_ok`); if nothing calls it the linker drops the literal.
  `build-release.ps1` scans each copied exe for it.
- **Test file names:** a Windows exe whose name contains `update`, `install`, `setup` or `patch`
  needs elevation (os error 740) without a manifest, and cargo test binaries have none. The
  update tests live in `crates/helper/tests/receiving.rs` for this reason.
- **`Local\VilicusUp`:** `Signal::Up`, raised by `background()` once the sessions are back; the
  watcher waits for it (30 s) to know the new background part came up. Only the watcher may
  wait on it: the named events are auto-reset, so a second waiter (the window, anything else)
  could take the signal first, the watcher would miss it, and every update would roll back.
- **Frozen update contracts:** the watcher is the OLD build judging the NEW one, and other
  builds read what a build writes, so these must stay compatible, like channel version 1:
  `Local\VilicusUp` raised once the sessions are back; exit code 0 of the new background part
  after it is up means Quit or hand-over (nothing is rolled back), so `background()` must
  never return `Ok` for a failure (any `Ok` return is taken as a user Quit; exit code 0 before
  "up" still rolls back); the `update-failed.toml` format (`[[failed]]` with `build`, `reason`,
  `at` = UTC `YYYY-MM-DDTHH:MM:SSZ`; written by the watcher, read by every later build); the
  stamp `VILICUS-STAMP-v1|<id>|<0|1>|END` (helpers, apps and `build-release.ps1` scan other
  builds' files for it). In legacy peer transfers an `update_piece` at an unexpected offset
  ends the transfer with `broken` (apps abort with offset `u64::MAX`).
- **Two starts of the new build:** between the old background part's end and the watcher's start
  of the new one, a window can start the new build itself. The watcher's child then finds
  `Local\VilicusHelper` held. While a watcher waits for `Up`, it stands by (`watch::stand_by`, at
  most 25 s) until the other one is up with the same build (it holds `Local\VilicusUp-<build
  id>`), raises `Up` again and exits 0. Such a build gets no trial: the watcher only follows its
  own child. If the old part never ended, the rollback doesn't record the build as failed.
- **Signed updates** ([signed updates](docs/signed-updates.md)):
  - Each Windows helper checks the latest stable GitHub Release at startup and every
    minute (`update::CHECK_EVERY`).
    It verifies the manifest against `crates/release/publisher-keys.txt` before downloading the
    Windows ZIP for its architecture. It checks the file size, hash, stamp and PE machine.
    With no keys or build ID it skips checks. Neither side advertises the legacy `update`
    feature and helpers refuse transfers from clients.
  - **After an install:** the background part writes the received manifest next to the exe.
  - **Frozen contract, like channel version 1:** the envelope and manifest format, the domain
    string `vilicus release manifest v1\n`, the key id rule (first 16 hex digits of the SHA-256
    of the raw key), the `ed25519:` key text and the file name.
  - **Tests:** use `vilicus_release::testing` keys and set `UpdateConfig.keys`, never the publisher's.
  - **Tools:** `vilicus-release` (keygen/sign/verify) is a separate, never-shipped binary.
- **Automatic updates** (`auto_update` in `helper.toml`, per computer, on when missing):
  - One worker (`update::Checker`) does the checks, the download and the wait for a quiet moment,
    so nothing overlaps and a waiting build isn't fetched again. A build that fails to download or
    install is left alone for 1, 3, 7, … up to 60 timed checks: a check a minute must not fetch
    the ZIP every minute.
  - The switch is read again for every decision, up to the moment of the install. An unreadable
    `helper.toml` counts as off. `Signal::CheckUpdates` (Install update) works with it off, and
    makes an update that already waits one somebody asked for.
  - **The window restarts itself** (`app/src/idle_restart.rs`, `App::restart_when_idle`, in
    `logic()`). Anything new in the window that a restart would lose belongs in `App::in_use`.
    eframe hands a minimized window its old events again on every tick, so `IdleRestart` counts
    only new ones.
  - The old window tells the new one how to open in `VILICUS_RESTART` (words; unknown ones are
    ignored, as the new window is a newer build). It is in `child_env`, so no child gets it.
  - Showing a maximized window raises it over the active one even without activating it, so it is
    placed behind the active window again after the first frame.
  - eframe saves size 0 and position -32000 for a minimized window on Windows;
    `minimized::SavedPlace` puts the last good place back.
- **The watcher runs from the last-good exe:** after an install the old exe is renamed to
  `vilicus-old-<time>.exe` and the watcher runs from that image (found through a handle held
  since start-up, not the file now at the exe's name: a rebuild may have replaced it). It never
  ends a process by a bare id and waits for `Local\VilicusHelper` to be free first. It starts
  the new build, and the old one in a rollback, with the `--listen` and `--shell` the old
  background part was given; its token override goes through the watcher's environment
  (`VILICUS_TOKEN`), never a command line, log or file.
- **The user's session ends during a trial:** that must not look like a failed build. The tray
  window exits 0 on `WM_ENDSESSION` (older watchers take that for a Quit), the watcher asks to be
  ended before the background part (`SetProcessShutdownParameters`), and a rollback stops at once
  while `SM_SHUTTINGDOWN` is set. Not tried with a real sign-out or restart yet.
- **A rollback replaces the exe in one step** (`watch::replace_exe`): Windows refuses to rename
  over a running exe, but not once the file has a second hard link. So the logon entry always
  finds an exe. Without hard links (FAT) it renames twice.
- **Leftovers:** `vilicus-old-*`, `vilicus-failed-*` and `vilicus-update-*.tmp` next to the exe
  are removed by `update::clean_dir` at start-up, and `build-release.ps1` removes
  `vilicus-old-*` in `dist`, each only when nothing runs from the file any more.
- **Hosts lock `dist\…\vilicus.exe` too:** `build-release.ps1` renames a locked exe aside
  (`vilicus-old-<timestamp>.exe`) and deletes old copies once free; no need to quit first.
- **Tests and hosts:** `HubConfig::default()` uses in-process hosts on a scratch pipe; dropping a hub
  doesn't end sessions, so tests end them with `end_all` guards (`TestHub`); the app crate's
  `tests/session_host.rs` starts real host processes via `CARGO_BIN_EXE_vilicus`.
- **Tests use scratch names and keys** (with the process id, and the test's name where tests
  run in parallel) for mutexes, events, the Run key and the marker key, and a temp
  `helper.toml`; never the real ones.
- **App icons:** the window and tray use `vilicus_helper::icon::rgba`. After changing the design,
  run `cargo run -p vilicus-helper --example export_icons` to refresh the ICO and PNGs in
  `assets/icons` and update the matching SVG. The app build script embeds the ICO using the
  Windows SDK resource compiler (MSVC) or windres (MinGW).
- **Windowless CLI output:** PowerShell doesn't wait for `vilicus` (GUI subsystem)
  unless its output is piped: `vilicus token | Out-Host` waits. Never pipe `install`:
  the detached `background` it starts inherits the pipe (std spawns with handle inheritance), so the
  pipe never closes while that background part runs.
- **Testing the binaries by hand:** point `APPDATA` / `LOCALAPPDATA` at a temp folder so
  `helper.toml`, `machines.toml` and `helper.log` stay out of the real profile. eframe's
  `app.ron` ignores that and goes to the real `%APPDATA%\vilicus\data` (Known Folder API). The
  registry ignores it too: on a machine without the `LogonChoice` marker the window under
  test takes it for a first run and writes the real Run value `Vilicus` (pointing at the exe
  under test) and the marker, and the window or background part moves a real `VilicusHelper`
  entry to the exe under test. Set the marker beforehand (`reg add HKCU\Software\Vilicus /v
  LogonChoice /t REG_DWORD /d 1 /f`) or accept it and clean up afterwards.
- **egui text-field focus leak:** Enter/Esc typed in a sidebar text field must not reach the
  session: the pane takes keys only when it had focus in the previous frame (`terminal.rs`).
- **Menus, popups and dialogs:** while one is open, or was when the frame began (the key or click
  that closes it), the pane sends nothing (`terminal::before_frame`, `covered`). egui's popups read
  Esc without consuming it, and the pane takes the free focus back at once, so focus alone
  doesn't show it.
- **Links and selection:** vt100 0.18 ignores OSC 8 hyperlinks, so only links visible as text
  (`http://`/`https://`) are found. vt100 raises the scroll offset when output arrives while
  scrolled back; the selection clears only on the pane's own scroll changes, not on that.
- **Clipboard writes (OSC 52):** ConPTY passes them through; `Screen::take_copy` keeps the latest
  (targets `c`, `s` or the default; `p` and cut buffers alone are ignored), and the window puts it
  on the clipboard only while it shows that session and has focus (`app::session_copy`, in
  `logic()`), else drops it. Reads (`?`) are never answered. Claude Code (2.1.x, Windows, no
  `SSH_CONNECTION`) copies a mouse selection with `powershell … Set-Clipboard` on the session's
  computer (2 s timeout, result unchecked) and OSC 52, and says "copied" either way.
- **Several windows, one session:** the window that last typed or clicked sets the session's
  size; the others show "Fit to my window". Mouse motion reported to the program never does
  (`TermOutput::takes_size`).
- **Title bar theme:** egui's `set_theme` also forces the native title bar to that theme
  (`Options::sync_window_theme`, on by default); in Windows light mode a forced-dark frame
  draws white-on-white. `install_style` turns the sync off so the frame follows Windows.
- **Persistence:** eframe's `persist_window` is on by default; the selection is restored only
  if the session still exists (sessions come back after the start-up wait: markers `%LOCALAPPDATA%\vilicus\hosts\<id>`, up to 5 s).
- **Machine network** (user docs: [the network](docs/network.md);
  tests: `crates/helper/tests/{network,discovery,links,joining,relaying}.rs`,
  `crates/client/tests/members.rs`):
  - **First frame:** a WebSocket whose first frame is **Binary** is a secure connection (mode byte,
    then Noise message 1); **Text** is the token login, unchanged. New window messages (`network`
    feature) go only to clients that announced `network` in `auth`; neither side has a catch-all
    for unknown types.
  - **The token rule:** a background part whose network has other members takes a token login
    only from this computer: loopback, or a peer whose IP equals the accepted socket's local IP
    (a window connecting to a specific `listen` address). A machine that has never had other
    members takes tokens from anywhere; one that once had members (`was_member` in `network.toml`,
    never cleared) keeps refusing remote tokens after a Reset, so a lost laptop's token stays
    useless. A `network.toml` that can't be read fails closed: the hub runs without a network
    (`Hub::network_broken` says why) but counts as a former member, never overwrites the file,
    and says so in the tray (tooltip, a notification at start) and to this computer's windows
    (an `error` without a request right after `auth_ok`, shown as the machine's error).
  - **Connections logging in are capped** (`server::Logins`): 256 from this computer, and apart
    from those 128 from other computers, 32 per address; one more is closed at once. A place is
    given back when the login is over. Before a login a 14-byte frame header makes tungstenite
    reserve up to the 4 MiB message limit, which can't be smaller until then: tokio-tungstenite
    fixes it when the connection is accepted, and a logged-in client's paste needs it.
  - **The key goes only to this computer's window:** `NetworkInfo.key` is pushed only to a plain
    token connection from this computer that announced `network`; never to a secure or relayed
    connection, never to logs, `Debug` or the UI.
  - **`network.toml`** (`%APPDATA%\vilicus`) holds the machine id, network id, the key, `was_member`
    and the members; written atomically. A user's rename of this machine survives restarts.
    Reset saves the new network first (and fails visibly if it can't), then sends `leaving`, then
    switches; `[[left]]` tombstones stop old records coming back.
  - **Discovery answers only when asked** and with exactly `{vilicus, name, port, tag}` (tag =
    hash of network id and the probe's nonce): never a key, token, machine id, network id or member
    count; nothing is announced unprompted. Tests use explicit loopback targets and scratch ports,
    never real broadcast. The answer's `name` is this machine's own member record name (at most
    64 characters); a too-long datagram (Windows' `WSAEMSGSIZE`) is ignored without the 500 ms
    pause other read errors get.
  - **Names from other machines:** `check_machine_name` drops control and bidi control
    characters, trims, and wants 1–40 characters; names merged from member lists (`members`,
    `hello`, a join's record) that fail it are kept as `(unnamed)`, the rest of the record taken.
  - **Own addresses:** with a specific `listen` IP (the VPN case) that `ip:port` is the only own
    address (`NetworkConfig::for_listen`) and the discovery responder binds to that IP; with
    `0.0.0.0` the system's addresses are sorted (private and CGNAT IPv4, other IPv4, IPv6; by
    address within each, so the same set never bumps the rev) before the cap of 8.
  - **Joins:** only the joining machine asks; it completes only when a member pressed Approve and
    the joining window pressed Codes match (either order, 120 s). 1 request per joining machine,
    3 per network; a member takes at most 10 join-mode connections per rolling 120 s (any
    outcome). A machine still listed may re-join when it has no live link here. Both sides save
    first: the asking machine joins only once `network.toml` holds the network, and a member
    writes `was_member` before the key goes out (undone if the machine never takes it).
  - **Identity check and overlapping private addresses:** the same 192.168.x.x address can reach
    different members at home and at the office. Every try (links and windows) checks the machine
    id on the far end's `Hello` / `auth_ok`; a different id means "not this address", it is never
    recorded for the member tried (a link try that reaches another member is kept as the link to
    that member). Parallel tries start 250 ms apart, the last address that worked first.
  - **Relayed connections:** a window reaches a member that isn't directly reachable through its
    own background part: a loopback (this computer's) WebSocket whose first frame is a Text
    `relay` with this machine's token; after `relay_ok` only Binary frames flow and the window
    runs its own secure handshake with the member, so a relay never sees plaintext. At most two
    links per route (a member's own link to the target, or one via a member that lists a link to
    it); 256 KiB credit per stream. A relayed peer is never "this computer": it may only log in
    with the key.
  - **Relay failures are logged quietly:** every window and `vilicus mcp` keeps retrying an
    unreachable member. Per member, `Hub.relay_failures` (`relay::Quiet`) logs the first
    failure, then at most one line every 5 minutes with the count. The line includes the
    routes tried (`relay::open` no longer logs them). A successful relay or splice ends the
    streak.
  - **Frozen cross-version contract, like channel version 1** (other builds read it; see
    `crates/secure/src/lib.rs`): the mode bytes (1 = member, 2 = join), the Noise patterns
    `Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s` (member, key as psk) and
    `Noise_NN_25519_ChaChaPoly_BLAKE2s` (join), the prologue `vilicus secure 1`, the chunk format
    (plaintext = flag 0 more / 1 last + at most 65,518 data bytes, nonce = frame number per
    direction from 0, text at most 16 MiB), the join code (sealed commit `sha256(n_i)`, nonce
    `n_r`, reveal `n_i`; code = first 4 bytes of `sha256(handshake hash ++ n_i ++ n_r)` as a
    big-endian u32 mod 1,000,000, six digits) and the relay's first frame (Text `relay`, answered
    `relay_ok` / `relay_failed`, then Binary forwarded unchanged). The known-answer tests in
    `secure` pin them.
  - **Sizes:** secure messages up to 16 MiB (a too-large one is replaced by a sealed `error`);
    what windows send to a helper stays capped at 4 MiB.
- **The phone page's files** (`web/src/files.rs`, `static/files.js`):
  - Each transfer has a WebSocket of its own (`/api/session/{id}/files`), not an HTTP upload: a
    browser hides the reason when an upload is refused early, and `fetch` has no progress. The
    gateway passes the bytes on through `client/src/transfer.rs`, which the desktop uses too.
  - The page may be from another build than the gateway it talks to (failover), so keep the
    messages (`Ask`, `Tell`) compatible.
  - A new file in `static/` goes into the route table, the digest in `routes` and `sw.js`'s list.
  - Page tests: `node --test crates/web/tests/files.mjs crates/web/tests/gateways.mjs` (CI's
    Format job).
- **Controllers** (user docs: [agents](docs/agents.md)):
  - **Tests** use `fake_claude`, or `command_override` plus `Hub::test_hook_event`; never the real
    `claude`.
  - **Files:** `%LOCALAPPDATA%\vilicus\claude\` (`hooks.json`, `sessions\` records, `spool\`,
    `controllers\` start files, `skills\`, `allowances.json`), `%LOCALAPPDATA%\vilicus\feed.json`,
    `%LOCALAPPDATA%\vilicus\notified.json`, `%APPDATA%\vilicus\controllers.toml`.
  - **Hook pipe and spool:** Claude Code runs `vilicus hook` per event; it hands the frame to the
    background part over `\\.\pipe\vilicus-hooks-<SID>-<logon session>` and exits 0 within about 1 s.
    A frame is acked ok only once applied; with no ack in time it goes to the spool folder, which
    the background part reads later.
  - **Session environment:** `VILICUS_SESSION` (the session id), `VILICUS_HOOKS` (the pipe) and
    `VILICUS_SPOOL` (the spool folder) are set in each Claude session and stripped from every
    other child (`child_env.rs`).
  - **The Vilicus skill** (`helper/src/skill.rs`, one text per role in `helper/src/skill/*.md`):
    - `Hub::spawn_session` prepares it for every session with the MCP tools (project workers,
      controllers, the root, restored ones too), never in a provider's or the user's folder.
    - Claude gets `--plugin-dir` first among the extras: `--mcp-config` takes several values.
    - Codex can't load a skill for one session (0.180: `skills.config` only turns known skills on
      or off). `VILICUS_SKILL` names the file, and `vilicus hook codex` announces it in
      `SessionStart`'s `additionalContext`, after a controller's role text.
    - Adding, renaming or removing an MCP tool means changing that role's text: a test in
      `mcp/src/tools/mod.rs` compares them.
  - **The hooks file is frozen in spirit:** six events (SessionStart, UserPromptSubmit, PostToolBatch,
    Stop, Notification, SessionEnd), exec form (`command` + `args`, a real `.exe`, no shell). Other
    builds run the file an older build wrote, so keep `vilicus hook` and the frame (version 1)
    compatible.
    PostToolBatch returns a waiting Claude session to working within the same turn. Only the
    main conversation counts. The hook strips tool inputs and results before forwarding or spooling.
  - **Background tasks keep a worker open:** Claude Code's Stop hook carries `background_tasks`
    (background shells and agents, any status); a task stays listed until Claude Code submits
    its `<task-notification>` as a prompt (a `UserPromptSubmit`), which starts the follow-up
    turn. The record keeps only whether the last snapshot listed any (`background_busy`), and
    a close-on-completion worker is not finished while it did, unless it ended. An explicit
    `[]` clears it only when the Stop answers an open turn. If a busy worker's Stop arrives
    without its prompt, Vilicus replays the spool first in case the prompt went there.
    A Stop without the field keeps it (builds without it, or an unreachable task
    registry), so such builds close as before if no snapshot ever listed work. The supervisor's
    close is traced as the `supervisor_auto_close` diagnostic stage.
  - **Compaction** fires a SessionStart with source `compact`, also in the middle of a turn: a
    working or waiting session stays that way, unless its turn is a typed `/compact`.
  - **A turn Claude Code starts itself** (a `<task-notification>`, a scheduled task) leaves the
    composer alone: a message pasted there keeps waiting for its Enter until the session is
    idle again, and a draft left to the user stays held.
  - **Esc fires no Stop,** nor any other hook (2.1.355 sends no `idle_prompt` after one either).
    Claude Code only writes `[Request interrupted by user]` (or `… for tool use]`) to its
    transcript, so `Claude::tick` reads the end of a working or waiting session's transcript
    once a second and ends the turn when that is the conversation's latest entry.
  - **A Codex hook can outlive its shell:** Codex runs hooks through PowerShell, which doesn't
    wait for `vilicus.exe` (GUI subsystem) and is gone about 20 ms later. A hook that can't walk
    up to Codex any more looks for it below the session's shell (`hook::cli_below`). A dropped
    `UserPromptSubmit` shows the whole turn as idle. The fake agent is a console program, which
    PowerShell does wait for: only `tests/hook_shell.rs` covers this.
  - **Pause:** never a second Esc into a session within 2 s of its last one, nor while it
    hasn't left `Working` since (a quick second Esc opens Claude Code's rewind selector, also
    across a quick Pause, Resume and Pause). While paused, a non-user paste keeps its Enter
    until Resume, and nothing else is pasted behind it.
  - **`/clear` and `/resume`** (SessionEnd `clear` or `resume`, then SessionStart in the same `claude`) end the record
    but keep its queue and the message in flight (whose Enter waits) for the SessionStart; a
    real end (the process watch, the console's exit) fails them.
  - **Turns answers** keep each session's newest 50 turns and 2 MiB in all, the newest kept
    (`claude::cap_answer`); `vilicus mcp`'s `read_session` asks for the last 7 days unless the
    controller gives `since`.
  - **Turning off a controller whose machine is away** (`turn_off_controller`, helpers with
    `remote_controller_off`): a connected member records a claim *of the away machine* with
    `on: false` and a newer rev; the links pass it on and the away machine turns its setting
    off when the claim reaches it (`apply_claims`, `TurnedOff::FromElsewhere`), unless it was
    turned on again later. Claims are per network: the helper refuses a target that isn't a
    member of its network, and when the winning claim has it on another machine. A plain off
    saved where a controller doesn't run still claims nothing. Windows get the claims in
    `controllers`; an away machine's on setting shows as off when the claim that wins across
    the lists of the connected machines that list it as a member (the helpers' order: rev,
    machine id, on) would turn it off there (`controller_form::superseded`). Only the turn-off
    can be saved for it meanwhile (its settings stay on that machine), sent through a connected
    machine that lists it as a member, else refused. An older build on the away machine
    ignores the claim and keeps running it; a machine starting up runs its controllers until
    its links bring the claim.
  - **Renaming a project** (`Hub::set_project`) moves its controller's row in `controllers.toml`
    (`Controllers::rename`, run from `Projects::store_with` just before `projects.toml` is
    written, and undone if that fails). A row already under the new name takes the old one, but
    a rename onto a controller that is on, here or by another machine's claim, is refused.
    - Off, no claim changes: an off setting claims nothing.
    - On, the same session goes on. The setting gets a newer rev, this machine claims the new
      name and gives up the old one (`on: false`). Its role file is rewritten with the setting:
      the supervisor restarts a controller whose file differs. Its restart counts
      (`take_renames`), today's caps and feed entries follow, and it is told the name.
    - Locks, in this order: `supervising` (the supervisor holds it through each check, else it
      would start a second controller), `renamed` (a start holds it until its session is listed,
      so a session still in direnv gets the new name), `projects`, `controllers`.
    - The controller's `vilicus mcp` keeps its first `--project` name on its command line and
      takes the current one from its session's label (`tools::controlled_project`).
      `Record::follows_rename` marks sessions started by a build that does; a rename is refused
      while another controller runs, but for a change of case.
    - Each machine renames only its own copy. MCP's `rename_project` asks the controller's machine
      first and alone, then the others. Older helpers refuse while their controller is on.
  - **Folder trust:** `--dangerously-skip-permissions` does not skip Claude Code's folder-trust
    question; a session sits at it and shows as stuck at start (60 s).
  - **Senders' tags in messages:** an agent trusts a message by its tag, so no other text may
    look like one. `check_name` drops control and bidi control characters and line separators
    from project and task names; names stored before that are looked up as they are
    (`projects::known_name`) and still load. `Hub::queue` and a first prompt pass everything but
    the user's own text through `MessageFrom::quote_tags`, which puts `> ` before a later line
    that reads as a sender's tag. `vilicus mcp`'s reports are one line each (`one_line`): names
    also come from older helpers.
  - **Reserved session names:** `Controller` and `Root controller` (`projects::check_task_name`);
    only the controllers' own spawns may use them.
  - **Cron schedules:** `PromptSchedule.cron` (parser in `vilicus_protocol::cron`, matched against
    the hub's `Clock` local time in `controllers::scheduler::next_at`) is honoured only by helpers
    announcing `cron_schedules`; older ones silently run `minutes`, so the client refuses to send a
    cron to them (`sets_cron`), and MCP stores 1440 minutes as the fallback. Windows that didn't
    announce `cron_schedules` drop the field when saving a whole list: `server::keep_cron` puts
    the stored expression back. A patch's empty `cron` clears it.
  - **Cron and daylight saving** (`scheduler::next_cron`): an expression that names every hour
    follows real time; any other goes by the local time (a skipped time is due right after the
    gap, a repeated one the first time only).
  - **Worker repeats** (`set_task_repeat`) belong to the project's controller, not to the session
    that set them: `Record::repeat_if_due` sends one for whichever session runs the project's
    controller here now, and nothing while none does. `TaskRepeat.controller` is kept for older
    builds, which send only for that session.
  - **Workers and schedules:** worker sessions have the scheduler MCP tools for the root
    controller on their machine (default) and their own project's controller (`project`).
    `vilicus mcp` keeps their children's normal permissions there too (`worker_permissions`):
    a worker's new schedule never skips permissions, and it changes the prompt or target of one
    that does only by turning skipping off in the same call. The helper can't tell a worker's
    request from a controller's, so the rule is the MCP server's.
  - **`vilicus mcp`:** dispatched before everything else in `main.rs`; writes only JSON-RPC to
    stdout (logs go to stderr); reads `helper.toml` and never creates it; takes no per-user named
    object.
  - **Who gets the messages:** new window messages go only to clients that announced
    `controllers` in `auth`; the new peer messages go to every link, and older builds ignore the
    new `PeerMsg` types.
  - **Known limitation, a project's own blocking Stop hook:** Vilicus's Stop hook still marks
    the session idle, so a message may be typed while Claude keeps working (Claude Code queues
    it; the delivery may count as failed).
  - **The controllers' wire enums are a frozen cross-version contract, like channel version
    1:** `ClaudeState`, `ClaudeRole`, `MessageFrom`, `FeedKind`, `FeedAuthor` and
    `NeedsYouState` and their wire names (in `SessionInfo.claude`, the feed, `feed.json`, the
    session records) are read by other builds. Only add variants: each has an `Unknown`
    (`#[serde(other)]`) that older builds read a new value as (no mark, never queued or typed
    into, never posted, never open).
- **GUI testing:** only send keys (`SendKeys`) after `GetForegroundWindow()` equals the app
  window; never lock the workstation or type prompts into a `claude` session.

## Product decisions so far (agreed with the user)

- **Mesh: every computer is equal.** Each computer runs a helper and can run the app, and the
  app on any computer must be able to see, start, control and organise everything the app on any
  other computer can. There is no main machine. So anything shared (sessions, their
  project/task labels, project definitions) lives on the helpers, each one the source of truth
  for its own machine, and every app shows the same merged view. The app keeps only per-computer
  view preferences (window, selection, folded panels). Check every feature against this: if it
  would only work, or only look right, from the computer where it was set up, it is wrong.
  The machine list is now the network's membership, shared by every member (see Gotchas, Machine
  network); `machines.toml` only lists machines outside the network and stays per computer.
- **A helper runs on every machine** (including the local one) and *starts* the agents itself, in
  a pseudo-console (ConPTY on Windows). It must run inside the logged-in user's desktop session
  (e.g. started at logon), not as a service or over SSH: the agents need access to the remote
  machine's UI, and Windows SSH sessions can't see the desktop. An already-open PowerShell window
  can't be attached to from outside — which is why the helper owns the console.
- Agents are normally started as PowerShell running a command (`pwsh -NoLogo -NoExit -Command claude`),
  so the user lands back at a prompt when the agent exits.
- **Network:** machines and the phone are expected on a LAN or VPN. Helper and app talk over
  WebSocket: members over Noise with the network key, this computer's window with a token, the
  phone over HTTPS to a web gateway. Token logins from other computers have no encryption of
  their own and rely on the VPN (see [the trust model](docs/security-model.md)).
- **Sessions outlive the app.** The helper keeps a `vt100` screen model per session; when the app
  (re)attaches it gets a snapshot (`screen.state_formatted()`) and then the live stream.
- The terminal view must be a real terminal emulator (Claude Code redraws, uses colours, moves
  the cursor), not a log view.
- **Phones use the web gateway** (`crates/web`, an HTTPS page with xterm.js) rather than a
  native app. Keep connection/session/terminal logic in shared UI-free crates so a native mobile
  client could later reuse the core.
- UI goals from the user: modern and customisable look, fast (GPU-accelerated preferred), portable.

## Toolchain (Windows)

Any one of these works; pick by machine. `scripts\dev-env.ps1` sets up the first and third.
`[profile.dev]` builds dependencies at opt-level 3. **On an ARM64 machine, always build for
ARM64:** x64 builds run under emulation and take 14–21 min clean instead of about 2.

- **ARM64 Windows (e.g. Snapdragon X), no Visual Studio needed:**
  ```powershell
  rustup toolchain install stable-aarch64-pc-windows-gnullvm --profile minimal
  winget install --id MartinStorsjo.LLVM-MinGW.UCRT --exact --scope user
  . .\scripts\dev-env.ps1
  cargo run -p vilicus
  ```
  Check a binary is really ARM64: PE machine field `0xAA64` (x64 is `0x8664`). Use a separate
  `CARGO_TARGET_DIR` per architecture if you switch back and forth, or cargo rebuilds everything.
- **x64 Windows, simplest:** default `rustup` (MSVC) — needs Visual Studio Build Tools with the
  C++ workload. CI uses this.
- **x64 Windows without Visual Studio:** `rustup` with the `x86_64-pc-windows-gnu` toolchain **plus**
  full MinGW binutils (e.g. `winget install BrechtSanders.WinLibs.POSIX.MSVCRT`), with MinGW's
  `mingw64\bin` on `PATH`. The `rust-mingw` component alone is not enough: recent `windows-sys`
  uses raw-dylib, which needs `dlltool`, and its `dlltool` needs `as`, which it doesn't ship.

There are no C/C++ dependencies; everything is pure Rust.

## UI library notes

egui was chosen over Makepad after two throwaway prototypes (since removed): same terminal core,
similar speed, but egui redraws only on change (0 % idle CPU, Makepad polls every 8 ms), has a
native title bar and had no input bugs in the test (Makepad dropped typed emoji and Alt+key).

- **Fonts:** egui loads Segoe UI, Cascadia Mono and Segoe UI Symbol from `C:\Windows\Fonts` at
  runtime and silently falls back if they're missing.
- **egui 0.37 API** differs from older tutorials: `eframe::App::ui(&mut self, ui: &mut Ui, frame)`,
  `egui::Panel::left/top` (no `SidePanel`), fonts measured via `ctx.fonts_mut(..)`, Ctrl+C/X/V
  arrive as `Event::Copy/Cut/Paste`, wheel via `Event::MouseWheel`.
- **vt100 0.18:** sizes are `NonZeroU16`; the window title arrives through `vt100::Callbacks`;
  scrollback via `screen_mut().set_scrollback(n)`.
- Shells set the window title to their exe path; the app shows the session name instead then.

## Testing GUI changes from Claude Code

Launch the exe, capture its window with a PowerShell script (user32 `EnumWindows` /
`GetWindowRect` + `System.Drawing` `CopyFromScreen`) and look at the PNG. Only send keystrokes
(`SendKeys`) after verifying `GetForegroundWindow()` is the app's window — otherwise the keys
land in whatever window is focused, possibly the user's own terminal. Close spawned processes
afterwards.
