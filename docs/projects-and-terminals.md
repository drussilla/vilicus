# Projects and direnv

A project is a named folder on one machine. Sessions started in a project open in that
folder and carry the project's name and, if you give them one, a name of their own. Each machine keeps its own projects in
`%APPDATA%\vilicus\projects.toml`; the app edits that file through the helper (**+ Project**),
so don't edit it by hand (a file the helper can't read is left alone and projects can't be
saved until you fix it).

In **+ Project** or **Edit project**, click **Browse…** beside the machine whose folder you want.
Choose a starting location on that machine, open subfolders, then click **Use this folder**.
Save the form to apply your choice. You can also type a full path, including when a helper
is too old to offer browsing.

**Load direnv** is off for a new project. With it on, a project's sessions start with the
environment of the folder's `.envrc`. That needs direnv for Windows, and the bash it runs the
`.envrc` with (for example Git Bash), installed on every machine whose projects use it. Run
`direnv allow` in the folder yourself: the helper never does. A project session that can't get its
environment doesn't start, and neither does one whose `.envrc` loads no variables (as a denied
one may); the app shows why. Plain sessions (**+ Shell**) never run direnv.

When direnv fails, the **+** form keeps what you typed and offers **Start without direnv**.
That starts this one session without the project's environment; the project's setting stays
as it is, and **Start** tries direnv again. The choice is for that one start: [restoring the
session](workspace-restore.md) later follows the project's setting again. A machine with an
older Vilicus shows only the error. Restored sessions, schedules, controllers and the sessions
controllers start never skip direnv: they report the error.

On a busy machine, Vilicus gives the project's `direnv export json` up to 90 seconds.
Each start loads the environment once. The helper keeps up to 2 MiB of export data
and the last 16 KiB of diagnostics. An oversized export fails the start.

Each helper runs up to two client-requested starts with **Load direnv** at once.
Four more can wait up to 10 seconds for a slot. If the queue is full or the wait
expires, try again after another start finishes. Plain shells and projects without
direnv skip this queue. See [machine action logs](terminal-performance.md#machine-action-logs)
to check where a slow start spent its time.

Two optional keys in `%APPDATA%\vilicus\helper.toml` tell the helper where to find them:

```toml
direnv = 'C:\Tools\direnv.exe'                      # default: direnv on the PATH
direnv_bash = 'C:\Program Files\Git\bin\bash.exe'   # sets DIRENV_BASH for direnv only
```

Set `direnv_bash` unless Git Bash comes first on the PATH the helper starts with: on a default
Windows PATH, `bash` is `C:\Windows\System32\bash.exe` (the WSL launcher), which can't run an
`.envrc`. A PowerShell profile that puts Git Bash first doesn't count: the helper starts at
logon, without it.

direnv keeps its allow list under `HOME`. Windows doesn't set `HOME`, so where it's unset the
helper runs direnv with `HOME` set to your profile folder (`%USERPROFILE%`), the same place
Git Bash uses. direnv reports everything bash's environment differs in, so a project session
also gets what Git Bash itself sets (`MSYSTEM`, `TERM`, `EXEPATH`, `PLINK_PROTOCOL`, and Git's
folders at the front of `PATH`), as a shell with direnv's hook would.

Write these paths as TOML literal strings (single quotes). In a double-quoted string `\` starts
an escape, so a path like `"C:\Tools\direnv.exe"` makes `helper.toml` unreadable, and with it
the token. The helper reads these keys when it starts: quit it from the tray and start it
again after changing them.

## Using projects in the app

The sidebar shows every machine's sessions as one tree: project → session. Each project
has a colour and, per machine, a folder.

- **+ Project** (below the tree) sets one up: a name, a colour from the palette of 8 swatches,
  **Load direnv**, and a folder per machine (a full path, like `C:\Work\Acme`). The name is
  optional: without one, a new project is called after its folder (`Acme`), or after the first
  one filled in when several machines have one. Leave a
  machine's folder empty if the project isn't there. If a folder doesn't exist on its machine
  yet, Save says so under that field (`… doesn't exist on Laptop: it will be created`) and turns
  into **Create folder and save**, which creates it there, with any missing parent folders.
  Change the field and the offer goes away. A machine with an older Vilicus answers `Folder
  not found` instead. A project's **⋯** menu has Edit and Remove (its sessions
  keep running). Edit is the same form with three tabs: **General**, **Controller** and
  **Schedules** (see [agents](agents.md)). One **Save** covers all of them. If something is
  wrong, nothing is saved: the tab with the first problem opens, and every tab and field that
  has one is marked until it is fixed.
- **+** on a project's header starts a session: name it if you like, choose the machine and the
  command (default `claude`). It offers only the machines that have a folder for the project and
  are online with a helper that supports projects; the form shows a choice when there is more
  than one.
- Right-click a project session, or a controller, for **Rename session…**. Only that session
  changes, also when others have the same name. Leave the field empty to show the title its
  program sets instead, as for a session you never named. The session keeps running, and every
  computer shows the new name. A controller keeps its `controller` mark whatever its name.
- **Close** in the session header, or a middle-click on its sidebar row, asks for confirmation.
  If the PC is offline, confirming removes the session from this window immediately. The window
  remembers the request across restarts and stops the session when it reconnects to that PC.
- A session's row shows its status dot, its name (or title) and its machine; hover for the title.
  When two sessions of a project have the same name, their rows show the title as well.
- A project with only one session, or only its controller, fits on its header line:
  `Acme · Login bug · Laptop` with the status at the right end. A click selects the session;
  there is nothing to fold.
- Earlier versions grouped sessions under tasks. Those sessions keep their task's name as their
  own, each until you rename it.
- **+ Shell** on a machine starts a plain session: no project, no direnv. Plain sessions are
  listed under **Other sessions**.
- Each project's colour shows on its sidebar row, on the folded rail and as a stripe on the
  left of the header above the console.
- Before sharing your screen, click the eye icon at the top of the sidebar or folded rail
  to hide project names. Project colours and feed filters
  stay visible, and new needs-you notifications use a generic message. Terminal output stays
  visible and may contain sensitive text. This computer remembers the setting. Click the
  crossed-out eye to show the names again.
- **«** folds the sidebar to a thin rail. Each session keeps its status dot, grouped by project
  colour. Click a dot to select it or hover for its state, project, name, title and machine. **»** unfolds it. A ⚠ at the
  bottom means a machine is offline or its desktop is locked; hover for details. Folding
  changes the console's size, and Vilicus then resizes the session to fit.
- **Load direnv** needs direnv set up on each machine (see [Projects and
  direnv](#projects-and-direnv)).
- **Old helpers:** a machine whose `vilicus.exe` predates projects shows *Update the helper to
  use projects here*. Its sessions still work and appear under **Other sessions**, but projects
  can't be set up or started there until you update it.

### Switch between recent sessions

Press **Ctrl+Tab** to return to the previous session in this window. Hold **Ctrl** and
tap **Tab** again to go further back. Release **Ctrl** to keep that session as the most
recent one. From the feed, **Ctrl+Tab** returns to the last session you viewed.

On supported Windows 11 systems, **Alt+Tab** can also show up to three recently viewed
sessions alongside the Vilicus window. To see them, allow recent tabs under
**Settings → System → Multitasking**. Selecting one brings its terminal to the front.
Closing a session from the switcher still asks for confirmation.

See [Restoring work after a restart](workspace-restore.md) for session recovery.

## Selecting, copying and links

- **Drag** over the console to select text; it is copied when you release the button, and a
  short "Copied" note shows. **Ctrl+C** still goes to the program as an interrupt: the text is
  already copied on release. **Ctrl+Insert** (and **Cmd+C** on macOS) copies the shown selection
  again; it never interrupts. In Claude Code (which takes the mouse itself) hold **Shift** while
  dragging, and for **double-click** (a word) and **triple-click** (a line) too. **Shift+drag**
  copies each displayed row on its own line, including blank lines and rows wrapped at the
  edge of the console. While you are
  scrolled back in the history a plain drag works there as well, even in Claude Code.
- **Claude Code's own selection** (a plain drag in it): Claude Code copies the text itself and
  shows its "copied" note. It asks the terminal to copy it (OSC 52), and Vilicus puts that on
  this computer's clipboard while the window shows that session and has focus; a copy that comes
  while the window is in the background is dropped. Claude Code also runs PowerShell's
  `Set-Clipboard` on the computer the session runs on, and shows its note whether that worked or
  not. Programs can't read the clipboard through the console.
- **Ctrl+click** (or **Cmd+click** on macOS) a link to open it in the default browser; the pane takes that click even when
  the program has the mouse. Only `http://` and `https://` links that are visible as text are
  found; a link hidden behind other text isn't seen. A `localhost` link printed by a remote
  session opens on this computer, not on the remote one.
- **Ctrl+click a file path** (or **Cmd+click** on macOS) to open it on this computer. For names with spaces, you can select the
  full path first, then Ctrl+click inside the highlight. Downloads start immediately. Relative
  paths use the session’s last recorded directory or its launch directory. If the file can’t
  be opened there, enter the source folder and choose **Retry**.
- **Ctrl+Shift+click a file path** (or **Cmd+Shift+click** on macOS) to copy its full path. A note beside the pointer shows the path
  that was copied. Relative paths are looked up in the same folders, then in the one the session
  started in. If there is no such file, the note says so and the clipboard keeps what it had. A
  `:line` ending isn't copied. For a session on another computer it is the path on that computer.
- From a connected network member, the desktop saves the copy in
  `Downloads/Vilicus/<project>/<session name>/`. Existing copies get a numbered sibling. Transfers
  lasting over 400 ms show progress and **Cancel** at the bottom right, including after switching
  sessions. Supported documents open with their associated app. For other file types, choose
  **Show in folder**. Local sessions open the original file.
- **Drop files on the window** to give them to the shown session. For a session on another
  computer of your network, they are uploaded to `upload/<session name>/` in the project's folder
  there (without a project, in the session's current folder). Existing files are never replaced:
  a second `log.txt` becomes `log (1).txt`. When all are uploaded, their full paths on that
  computer are copied and typed into the session you dropped them on, also when you have switched
  to another one. Enter isn't pressed. A card at the bottom right shows progress with **Cancel**,
  then the paths with **Copy** and **Insert**.
  - A path that a shell could split or change is typed in quotes.
  - For a session on this computer nothing is copied: the path of the file you dropped is used.
  - Vilicus puts a `.gitignore` in each session folder it makes under `upload`, so Git doesn't
    list the files. It never deletes uploads.
  - Folders can't be uploaded. Both computers need a Vilicus version with uploads.
  - On Linux, dropping files needs an X11 session; it doesn't work under Wayland.
