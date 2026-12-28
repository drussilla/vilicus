# Installation and desktop setup

Open **Settings** at the bottom of the sidebar, or use the gear on the folded rail.
Settings apply to this computer. You can start Vilicus in the background at login,
hide project names in the app and notifications, set up [phone access](web-ui.md)
and choose [how Vilicus updates](#updates). Hiding names leaves terminal output visible.

## Download

Get the archive for Windows or macOS (x64 or ARM64), or Linux x64 (glibc 2.30 or newer), from the
[latest release](https://github.com/drussilla/vilicus/releases/latest). Extract it to a
permanent folder you can write to, then run `vilicus.exe` or `./vilicus`. The sections below also
cover building from source.

`vilicus.exe` isn't code-signed, so Windows may warn about an unknown publisher. To check that a
download is complete and unchanged, compare its SHA-256 hash with the `SHA256SUMS` file on the
release page: `Get-FileHash <file>` in PowerShell, or `sha256sum <file>` on Linux.

## Linux desktop

To build it yourself, use this checkout with a current Rust toolchain, a C compiler and the system
Wayland or X11 libraries. Run the resulting native executable to open the desktop window.

```sh
cargo build --locked --release -p vilicus
./target/release/vilicus
```

The window starts the background process automatically. To start it at desktop login,
put the executable at its permanent path and turn on **Settings → Start at login** or run `vilicus install`.
`vilicus uninstall` removes the login entry. For a foreground helper, use `vilicus background`
and stop it with Ctrl+C. When the background process stops, its PTY sessions stay running
and reconnect when it starts again. The helper log is at
`${XDG_STATE_HOME:-$HOME/.local/state}/vilicus/helper.log`, and its settings are at
`${XDG_CONFIG_HOME:-$HOME/.config}/vilicus/helper.toml`.

For a command session, Vilicus uses `$SHELL` or `/bin/sh`. Use `vilicus install --shell /path/to/shell`
to change the command shell. Managed Claude and Codex sessions use their installed CLI
through `/bin/sh`. In a local project's **⋯** menu, **Open in terminal** opens a separate
terminal at that project's folder. Vilicus uses your desktop terminal or a supported emulator
on PATH. Set `VILICUS_TERMINAL` to an executable name or absolute path to override it.

**Find machines** uses LAN broadcasts and, on Linux, also probes known LAN neighbors
directly. It checks your helper's port and the default port (7777). For a machine across a VPN or subnet, or one listening on a different
port, use **Join by address** with that machine's IP and port, then compare the codes in both
windows. Linux builds are updated manually. The tray is a Windows feature.

## macOS desktop

Choose the `macos-arm64.zip` suffix for Apple silicon or `macos-x64.zip` for Intel.
Extract the ZIP into a dedicated folder such as `~/Applications/Vilicus` that you own
and only you can write to. Keep the executable and `vilicus-release-macos.json` together.
In Terminal, change to that folder and run `./vilicus`. The same executable opens the
desktop window and accepts CLI commands. You can add the folder to your PATH.

Check the SHA-256 sum against the release. Each Mac executable is covered by the
[Vilicus publisher signature](signed-updates.md#macos). Releases without an Apple
Developer ID use ad-hoc code signing and macOS may block the first launch.
Check the release notes for notarization status. Leave Gatekeeper enabled.

If a release predates the Mac archives, or you prefer a source build, install the Xcode
Command Line Tools (`xcode-select --install`) and a current Rust toolchain (`rustup`):

```sh
cargo build --locked --release -p vilicus
./target/release/vilicus
```

Opening the window starts the background process automatically. Put the `vilicus` binary at a
permanent path and turn on **Settings → Start at login** (or run `vilicus install`) to write the
per-user LaunchAgent at `~/Library/LaunchAgents/io.github.drussilla.vilicus.plist`;
`vilicus uninstall` removes it. Closing the window or restarting `vilicus background` leaves
running PTY sessions alive in their own `vilicus session-host` processes, and they reconnect when
the helper starts again.

By default, settings, logs and web pairing state live under
`~/Library/Application Support/vilicus` (`helper.toml`, `helper.log`, `web/`), while
`XDG_CONFIG_HOME` and `XDG_STATE_HOME` are still honored when set. Command sessions start an
interactive login shell (`$SHELL`, `/bin/zsh` or `/bin/sh`) and include standard Homebrew and
user binary directories (`/opt/homebrew/bin`, `/usr/local/bin`, `~/.local/bin`, `~/.cargo/bin`)
on `PATH` when present so installed `claude`, `codex` and `direnv` CLIs are found even when the
helper starts from `launchd`. In a local project's **⋯** menu, **Open in terminal** opens
`Terminal.app` at the project folder (set `VILICUS_TERMINAL` to override).

**Find machines** uses LAN broadcasts and known ARP neighbors; across a VPN or subnet, use
**Join by address**. Source builds require manual updates. To switch to automatic updates,
stop the source-built background process once, launch the published binary, and update your
login setting if the installation path changed.

## Install on Windows

For a local build, follow the [Windows setup instructions](../CONTRIBUTING.md#getting-the-code-building)
and run `cargo build --locked --release -p vilicus`. Start `target\release\vilicus.exe`.

### Packaging signed Windows releases

Publishers with a [signing key](signed-updates.md) can build both architectures with `.\scripts\build-release.ps1 -Publish` (see [CLAUDE.md](../CLAUDE.md) for the
toolchain). It writes `dist\arm64\` and `dist\x64\`, each with `vilicus.exe`, the Vilicus license and the Cascadia and xterm.js notices, and prints
each exe's PE machine (`0xAA64` = ARM64, `0x8664` = x64) and checks that the copied exe carries the build's stamp.
On an x64 PC it builds x64 only. Every build gets a build id (UTC time and commit); `-Publish` marks it as
published and needs a clean tree (commit first). For [automatic updates](#updates), publish the
signed manifest and packages on GitHub Releases. Building locally leaves the files in `dist`.

The desktop and web terminals bundle Cascadia Mono NF with Nerd Font icons. No font installation
is needed. The bundled files are from [Cascadia Code v2407.24](https://github.com/microsoft/cascadia-code/releases/tag/v2407.24)
and use the [SIL Open Font License](../assets/fonts/Cascadia-LICENSE.txt).

To use a different font in the desktop terminal, set `VILICUS_TERMINAL_FONT` to the full path of a
monospace `.ttf` file. For example, from PowerShell in the folder containing `vilicus.exe`:

```powershell
$env:VILICUS_TERMINAL_FONT = 'C:\Fonts\YourNerdFontMono-Regular.ttf'
.\vilicus.exe
```

## Set up a machine

`vilicus.exe` is one program that runs as two processes: the window, and a windowless
background part with a tray icon that starts the agents and keeps them running. The background
part must run in your desktop session, not as a service. Sessions keep running when the window
closes, and also after Quit (each in its own host process).

1. **Copy `vilicus.exe`** to the machine, for example to `%LOCALAPPDATA%\Programs\vilicus\`, and run
   it from the place it should stay: the logon entry points at that path. Use a folder you can write
   to. Updates need to write next to the exe, which usually requires administrator rights in
   `C:\Program Files`. Running the app again brings the existing window forward.
2. **The first run** adds the logon entry (the value `Vilicus` in
   `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, no administrator rights needed) and
   starts the background part. A tray icon appears; closing the window leaves it running.
   The welcome window offers the AI CLIs it finds on this computer. Choose one to start
   your root controller and get help creating your first project.
   Turn off **Settings → Start at login** to remove the logon entry. The tray's **Start at logon**
   and `vilicus uninstall` also work. Vilicus remembers your choice (the value `LogonChoice` in
   `HKCU\Software\Vilicus`). Sessions keep running after Quit, so to remove Vilicus use
   **End all sessions…** first (the hosts lock the exe until then).
3. **Firewall.** The first time the background part listens, Windows asks whether to allow it
   through the firewall. Allow it on the private network (and the network your VPN uses):
   machines find each other with UDP and talk over TCP, both on the listen port (7777 by
   default). Keep that port closed to public networks.
4. **Bind to the VPN address.** By default it listens on `0.0.0.0:7777`, i.e. on every network
   interface. Better to listen on the machine's VPN address only:
   `vilicus install --listen 100.64.0.5:7777`. That keeps the address in
   `%APPDATA%\vilicus\helper.toml` (`listen = "100.64.0.5:7777"`), where the background part
   reads it however it is started: at logon, by the window or by `install`. The other members
   then know this machine at that address only, and discovery answers only there. Every client still
   needs the network key (or a token, from this computer and for machines outside the network). If that address doesn't exist yet when it starts (the VPN connects after
   logon), or the port is taken, it doesn't exit: it tries again every 5 seconds (the log says
   `cannot listen on … yet`, at most every 5 minutes). `--shell <path>` chooses the shell
   sessions run in (default: PowerShell 7, else Windows PowerShell), kept as `shell` in
   `helper.toml`. To change them later, run `install` again or edit `helper.toml`; a background
   part that is already running keeps its old options until you quit it from the tray and open
   Vilicus again. `--listen`/`--shell` given to `vilicus.exe background` itself win over
   `helper.toml`.
5. **Add it to your network** (every machine after the first): see
   [Your machines](network.md#your-machines-the-network). Nothing needs copying and no token goes into a
   file. A machine that is not on the network can still be added by hand with its token, see
   [Machines outside the network](network.md#machines-outside-the-network).

`vilicus install` and `vilicus uninstall` do the same as the tray's **Start at logon** for
scripted setups (`install` also writes `--listen`/`--shell` into `helper.toml` and starts the
background part now). Don't pipe `install` (`| Out-Host`, `| more`, …): the background part it
starts inherits the pipe, so PowerShell would wait until that part exits.

### The tray menu

- **Open Vilicus**: opens the window, or brings it forward.
- **Copy token**: puts this machine's token on the clipboard.
- **Start at logon**: adds or removes the logon entry.
- **End all sessions…**: ends every session on this computer, running or exited; it asks first when some run
  (grayed out when there are no sessions).
- **Reset network…**: leaves the network, see [Rename and Reset](network.md#rename-and-reset). It asks
  first (grayed out while this computer is alone: no other members).
- **Quit Vilicus**: closes the window and stops the background part. Sessions keep running, each
  in its own `vilicus.exe session-host` process; open Vilicus again and they are back, with their
  screens (up to 5 s after start-up). Closing the window does not stop anything either.

The tooltip shows how many sessions run. When another machine asks to join, a notification
names it and shows its code; the request, with the same code, is also in the window.

### Updating `vilicus.exe`

Quit Vilicus from the tray (sessions keep running), replace `vilicus.exe` at the same path (the
logon entry points at it) and open it again: the new background part takes the running sessions
over. The running session hosts lock the old file, so `scripts\build-release.ps1` renames a
locked `dist\<arch>\vilicus.exe` aside (`vilicus-old-<time>.exe`) and deletes old copies once
they are free. A copy by hand needs **End all sessions…** first, or the same rename. The first
switch to this version still ends the sessions: they live inside the old background part.

### Updating from `vilicus-helper.exe`

1. Quit the old helper: end `vilicus-helper.exe` in Task Manager. This stops the agents it runs.
2. Copy `vilicus.exe` and open it once. It moves the old logon entry to `vilicus.exe background`
   and its `--listen` and `--shell` options into `helper.toml` (options already set there
   stay).
3. Only then delete `vilicus-helper.exe`: until the new window has run once, the old logon
   entry still points at it.

Copying the new `vilicus.exe` over `vilicus-helper.exe` (keeping that file name) also works:
the old logon entry's `run` is accepted, and the background part moves the entry and its
options itself when it starts. While the old helper still runs, the window says so at the top
of the sidebar.

The log is `%LOCALAPPDATA%\vilicus\helper.log`; at 5 MiB it moves to `helper.log.1` (one old
file is kept). The token is never written to it. `vilicus.exe background` in a terminal shows
the same lines there, but only while no background part runs (quit it from the tray first;
otherwise it exits with an error). Ctrl+C stops it and keeps its sessions (use **End all sessions…** to end them);
its tray icon stays until you hover over it. `--token <t>` or the `VILICUS_TOKEN` environment variable override
the token file; an empty token is refused.
Sessions don't inherit `VILICUS_TOKEN`, nor the markers of a Claude Code session the background
part was started from (`CLAUDECODE`, `CLAUDE_PID`, the session id, child-session and messaging
variables). Claude Code settings you set yourself, like `CLAUDE_CODE_USE_BEDROCK`, are passed
through.

## Set up the app

The window connects to this computer's background part (at the configured `listen` IP when it
is a specific one, such as a VPN address, otherwise `127.0.0.1:<port>`), then to the members of
the network (see [Your machines](network.md#your-machines-the-network)), then to the machines in
`%APPDATA%\vilicus\machines.toml` that are not members. A change of membership rebuilds the
list, as **Reload** does.

`machines.toml` holds only machines outside the network, one `[[machine]]` block each, with the
address the background part listens on and the token that `vilicus token | Out-Host` printed
there (it creates the token on the first call; it is also in the tray's **Copy token** and in
`%APPDATA%\vilicus\helper.toml`; anyone who has it can run commands on that machine):

```toml
[[machine]]
name = "Build box"
address = "100.64.0.5:7777"
token = "…"
```

Names must be unique: the app remembers the selected session and each machine's New session
form (command and folder) by machine name. It also remembers the window size and position,
whether the sidebar is folded to the rail, which projects are folded and the last command used
per project.
These are stored by eframe in `%APPDATA%\vilicus\data\app.ron`. After editing `machines.toml`,
click the **Reload** circular arrow at the top of the sidebar to apply it. If the file has an error, the app shows it
with a Reload button. Hover over or click a computer's status dot to see why it is offline
while Vilicus retries. Click **Computers** to collapse the list to its bottom header or
expand it again. Vilicus remembers this choice on each PC.

One paste goes to the helper as one message of at most 4 MiB, i.e. about 3 MiB of text. A
larger paste is refused: the helper closes the connection and the app reconnects without it.
(What a member sends back, such as a large screen snapshot, may be up to 16 MiB.)

Firewall: the background part listens on TCP and UDP port 7777 (change it with `install
--listen`). Windows asks to allow it the first time; allow it on the private network (and the
VPN's profile) and keep the port closed to public networks. Connections between network
members are encrypted by Vilicus with the network key; token logins (from this computer, or for
machines outside the network) are not, so rely on the VPN for those and keep tokens secret.

## Updates

On Windows and macOS, Vilicus updates itself. It checks for a new release at startup and every
minute, installs it once no session has had input for 30 seconds, and restarts the open window.
Sessions keep running. To stop this, turn off **Settings → Update automatically**. Each computer
has its own switch.

To update by hand, choose **Settings → Check for updates** to verify the latest signed GitHub
release manifest and compare its build ID with the running window. On Windows and macOS,
**Install update** asks the background process to check again and apply an eligible update. Click
**Restart** when the update is ready. All of this also works with automatic updates off. On Linux,
update manually from **GitHub Releases** or a fresh source build.
Development builds without an ID can look up the latest release and need a manual install.

On Windows and macOS, each background part checks the [latest stable GitHub Release](https://github.com/drussilla/vilicus/releases/latest)
at startup and every minute. It can update while the window is closed and the other machines
are offline. Each PC needs HTTPS access to GitHub and its release asset servers. A failed
check is tried again a minute later. A new build that can't be downloaded or installed is tried
again after growing pauses, up to about an hour. While checks keep failing, Vilicus logs about
one line an hour.

- **The switch** is `auto_update` in `helper.toml` (`true` when missing). Turning it off also stops
  an update that is downloaded and waiting for a quiet moment, unless you chose **Install
  update** for it. While the file can't be read, nothing updates by itself.

- **Eligibility** depends on the build ID shown when you hover over a machine in the sidebar.
  The background part skips older and equal builds and builds that failed on this PC.
  Development builds without an ID (`cargo build`, `cargo run`) skip checks. Linux updates
  remain manual.
- **Downloads** start with the [signed release manifest](signed-updates.md). After verifying
  the publisher's signature, Vilicus downloads the ZIP for its processor type and checks
  the executable against the manifest.
- **Installation** starts after 30 seconds with no input to any session. On Windows the old
  exe stays next to the new one as `vilicus-old-<time>.exe` while it is in use.
- **Mac installation** checks the code signature and runs the new binary's `build-info`
  before replacing the file atomically. The background process restarts in place, keeping
  its options. Session hosts stay alive. If the OS refuses to start the replacement, the old
  binary is restored. The Windows ten-minute crash trial does not run on Mac.
- **Upgrading from a version that relied on other machines** requires installing a release
  with GitHub checks on each PC once. Windows no longer send executables to connected machines.
- **Options** given to `vilicus background` itself (`--listen`, `--shell`, `--token` or
  `VILICUS_TOKEN`) stay in force after an update and after a rollback.
- **Restart:** when the background part on this PC runs a newer build than the window, the window
  shows `Vilicus was updated` with a **Restart** button; it closes and starts the new one. With
  automatic updates on, the window does this itself after 30 seconds without keyboard or mouse
  input in it, also while it is in front. It shows the same session or feed again, stays
  minimized if it was, and leaves the keyboard to the program you are using.
- **The window waits** while a restart could lose something: an open dialog, menu or sidebar form,
  a reply or address you typed, a download card, an unfinished or failed upload, a computer joining the network, selected text,
  or a terminal scrolled back. It tries each build once by itself. If the new file fails its
  check, the window stays open with the **Restart** button.
- **Windows trial and rollback:** the new background part has 10 minutes to prove itself. It must come up
  within 30 seconds and bring the sessions back. If it can't be started, ends or doesn't come up
  within those 30 seconds (whatever its exit code, 0 included), or exits with an error or crashes
  later in the trial, the old one is restored and started again, the new exe is renamed
  `vilicus-failed-<time>.exe`, and the build is noted in `%APPDATA%\vilicus\update-failed.toml`.
  The sidebar shows `update to … failed: …` and the background part skips that build.
  Delete the file (or the entry) to allow it. Once it is up, a normal Quit (exit code 0) doesn't
  count as a failure: nothing is rolled back or recorded. Nor does signing out, restarting or
  shutting down Windows: that ends the trial, and the new build starts at the next logon.
- **`vilicus build-info [FILE]`:** prints the build id, `published` or `not published`, and the
  processor type of `FILE` (default: this exe). Pipe it (`| Out-Host`) so PowerShell waits.
