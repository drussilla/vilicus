# Trust model

Vilicus gives you remote control of terminals. Typing into a terminal runs commands as you, so
**whoever can connect to a Vilicus background part can do anything you can do on that machine.**
This page lists who that is, what protects the connections, what is stored, and what to do
when a device is lost. Report problems privately, see [SECURITY.md](../SECURITY.md).

## Who can connect, and what they can do

| Who | How it proves itself | Encryption | What it can do |
| --- | --- | --- | --- |
| This computer's window, `vilicus mcp` (controllers) | The machine's token from `helper.toml`, over loopback or this computer's own `listen` address | None needed (it stays on this computer) | Everything: see, start, type into and end sessions; edit projects and controllers; join or reset the network |
| A member of your network (another of your machines, or its window) | The network key, in a Noise handshake | Noise (ChaCha20-Poly1305) | Everything, on every member |
| A window relayed through a member (office/home) | The network key, end to end; the relaying machine can't read it | Noise, end to end | Everything |
| A machine joining | A six-digit code that both sides compare, approved on a member and on the new machine | Noise | Nothing until approved; then it gets the network key and is a member |
| A paired phone or browser | A device signing key enrolled with the pairing card's code | HTTPS (the gateway's certificate; compare its fingerprint with the card) | See every session of the network, type text and keys (Esc, Ctrl+C) into them, upload files for them, and download any file your account can read on their computers |
| Another computer with the token (`machines.toml`) | The token | **None of its own**: rely on your VPN or LAN | Everything. Accepted only by a machine that has never had other network members |
| Anyone on the local network | — | — | Find a machine by asking: the answer has its name, port and a tag, never a key or token |

Notes:

- **Members trust each other completely.** A compromised member can control every other member,
  including running commands in their terminals. Only add machines you control.
- **Listening address:** the background part listens on `0.0.0.0:7777` (every interface) by
  default. Prefer your VPN address (`vilicus install --listen <vpn-ip>:7777`) and allow the
  port only on private networks in the firewall. See [installation](installation.md).
- **This computer's token stays on this computer.** Before sending it, the window, `vilicus mcp`
  and the web gateway check that the connection reached this computer. While the VPN is off, its
  address may be another computer's: they then send nothing and show the reason.
- **Tokens from other computers** are refused once a machine has (or ever had) other members, so
  a copied token stops working when you use the network.
- **Connections that don't log in** are closed after 10 seconds, and at most 128 from other
  computers (32 per address) are served at once. This computer's windows, controllers and web
  gateway have an allowance of their own, so others can't lock them out.
- **Dropped files** go to another computer only over an encrypted connection between members (or
  its relay), never with a token alone. The receiving computer chooses the folder, makes the
  name safe, refuses an `upload` folder that is a link, and never replaces a file. A cancelled
  upload leaves no partial file.
- **Files from and to a phone** pass through the web gateway, which keeps none of them, under the
  same rules. Each transfer is signed like the page's other requests, and stops when the phone's
  pairing is removed. Being able to download files adds convenience, not new power: a paired phone
  can already type commands into your terminals.
- **The web gateway** is off until you enable it, and listens only on the address you choose.
  An optional [HTTPS hostname](web-ui.md#use-an-https-hostname) adds one exact browser
  origin. A reverse proxy terminating HTTPS can read pairing codes, terminal contents
  and input. Only use a proxy you trust and verify its upstream TLS connection. The
  fingerprint on the pairing card belongs to the direct gateway.

## Updates (Windows)

Each Windows and published macOS background part checks the latest published release of `drussilla/vilicus` over
HTTPS, at startup and every minute, unless [automatic updates](installation.md#updates) are off.
These requests use no GitHub credentials. GitHub and its asset servers can see the
requesting IP address and the requested asset, including the architecture for a ZIP download.
The helper rejects executable transfers from windows and network members.

The running build uses its compiled-in publisher keys to verify the
[signed manifest](signed-updates.md) before downloading the ZIP. It checks the executable's
size, SHA-256, processor type, build ID and published mark before installation. Only newer
builds qualify, and a build that failed here is skipped. Existing older helpers retain their
previous update behavior until replaced.

On macOS, the publisher signs a [separate manifest](signed-updates.md#macos).
The updater checks the native code signature as well. An ad-hoc code signature
provides no Apple-verified publisher identity. Only the compiled-in Vilicus keys
can authorize an automatic update.

## Agents run with your permissions

Claude Code and Codex sessions run as you, in the project's folder. By default, Vilicus starts
the root controller, new Codex and Claude sessions, and workers started by controllers with their
provider's permission prompts **skipped** (`--dangerously-skip-permissions`, and for Codex
`--dangerously-bypass-approvals-and-sandbox`, which also turns off its sandbox). Untick **Skip
permissions** in the new-session form or the controller settings to keep the provider's own approvals.
Controllers can start, rename and type into sessions of their project through `vilicus mcp`;
the root controller can rename any project's sessions, and a worker only itself and the sessions
it started. A project controller can rename its own project, the root controller any project;
workers can't.
See [agents](agents.md).

## What is stored

Everything stays on your machines; Vilicus has no server and sends nothing elsewhere. Windows
paths are shown; on Linux the same files live under `~/.config/vilicus` and
`~/.local/state/vilicus`, and on macOS under `~/Library/Application Support/vilicus`.

| File | Contents | Sensitive |
| --- | --- | --- |
| `%APPDATA%\vilicus\helper.toml` | Token, listen address, shell | **Yes** (token) |
| `%APPDATA%\vilicus\network.toml` | Network key, members and their addresses | **Yes** (key) |
| `%APPDATA%\vilicus\machines.toml` | Machines outside the network, with their tokens | **Yes** |
| `%LOCALAPPDATA%\vilicus\web\` | Pairing card, the gateway's TLS key, enrolled devices | **Yes** |
| `%APPDATA%\vilicus\projects.toml`, `controllers.toml` | Projects, folders, controller instructions and schedules | Your instructions |
| `%LOCALAPPDATA%\vilicus\feed.json` | Needs-you entries, replies, summaries | May quote agent output |
| `%LOCALAPPDATA%\vilicus\claude\` | Session records (command, arguments, labels, conversation ids), hook spool, allowances, the skill given to agents | Launch settings |
| `%LOCALAPPDATA%\vilicus\helper.log`, `actions\` | Log and action timings; the token is never written | Low |
| `%APPDATA%\vilicus\data\app.ron` | Window layout and view preferences | No |

Terminal contents and scrollback are kept in memory by each session's host process and are not
written to disk by Vilicus. The agents themselves keep their own transcripts (for example
Claude Code under `~/.claude`), which Vilicus reads to show a session's turns.

## A lost or stolen device

**A laptop (or any member):**

1. On every remaining machine, press **Reset network…** (tray, or **⋯** on this computer's
   row). Machines that are off now must do it once they're back: until a machine resets, the old
   key still opens it.
2. Pick one remaining machine and have the others **Ask to join** it.
3. If the laptop served the web UI, revoke its phones' enrolments on the other gateways
   (below) and rotate their pairing cards.
4. Sign out of Claude Code, Codex and any other accounts the laptop was logged in to, from their
   providers' websites.

A machine that once had members keeps refusing token logins from other computers, even after
its own reset, so a token copied from the laptop stays useless. See
[the network](network.md#rename-and-reset).

**A phone or browser:** on the gateway where it paired, run `vilicus web --devices IP:PORT`,
then `vilicus web --revoke IP:PORT PHONE_ID`. The revocation reaches the other gateways over
member connections; run it on any gateway that is offline once it's back. To reset all phones
of a gateway, stop it, delete its pairing card and start it again. See
[phone pairing](web-ui.md).
