# Restoring work after a restart

**Settings → This computer → Restore sessions at startup** is on by default. Turn it off
to have Vilicus ask before reopening lost sessions. Each computer saves its own choice
as `auto_restore` in `helper.toml`. A missing key means on. If the helper cannot read
the choice, it skips automatic launches.

The setting takes effect when that computer's background helper next starts, including
at sign-in if **Start at login** is on. You can leave the window closed. Opening a window
or connecting to a remote computer does not trigger another restore. With either setting,
surviving hosts reconnect first, and Vilicus leaves late hosts that still hold their markers
alone.

## What reopens automatically

- Managed Claude and Codex chats resume by their saved conversation ID, with the project,
  session name and launch directory. Vilicus uses normal provider permissions and leaves
  out custom arguments, permission bypasses and the original prompt. It does not submit
  drafts, queued messages or keystrokes to the new terminal.
- Shells open at a fresh prompt in the last recorded filesystem directory, falling back
  to the launch directory if no change was recorded. This also applies to an open shell
  after its agent ended. Vilicus uses the computer's current shell. Shell profiles and
  configured project direnv settings still apply, also to a session you started with **Start
  without direnv**: if direnv fails, that session isn't restored and Vilicus shows why.
  Commands, running processes, scrollback and unsaved editor state cannot be recovered.
- Closing a session or ending its terminal removes it from recovery. Closing only the
  window leaves it running. Controller and child assignments that close on completion
  are excluded. Project and root controllers follow their own startup settings.

## When Vilicus asks

The desktop app lists the remaining sessions by machine, project, name and type. For
example, a missing folder, unavailable provider or missing conversation ID leaves that
entry for review while the others can open. Vilicus tries automatically once per helper
start. After a successful launch the provider may still reject a missing or expired
conversation or ask for approval in the terminal.

**Restore** uses the saved launch settings, including custom provider arguments and any
permission bypass shown in the list. Without a conversation ID this manual choice opens
a new chat. **Discard saved sessions** forgets the listed entries and keeps project
definitions. Closing the window leaves the choice pending. An unreadable workspace is
left untouched and logged by the helper.
