# Phone access over the VPN

Open Vilicus on the Windows, macOS or Linux computer that will serve the web UI. The gateway and
browser assets are built into the desktop executable. To build it from source, run
`cargo build --locked --release -p vilicus` (on Windows, first run `. .\scripts\dev-env.ps1`
in PowerShell).

1. Open **Settings** at the bottom of the sidebar (the gear on the folded rail). Find **Web UI**.
2. Check the suggested LAN or VPN address and port, then click **Enable**.
3. When the status shows **Running**, click **Open pairing card**. Connect your phone to the
   same LAN or your VPN and scan the QR code. On first connection, compare the certificate
   fingerprint with the one on the card.

The background process serves the UI while the window is closed and remembers the address
across restarts. If the computer comes back with a different LAN address (DHCP), and exactly one
of its IPv4 addresses is in the old address's subnet for 30 seconds, the web UI moves there by
itself and keeps its pairing code and paired phones. Phones see a new certificate fingerprint
once, and a bookmark of the old address reaches it only through another gateway. To keep
bookmarks working, give the computer a fixed address (a DHCP reservation). With no single
replacement, the panel says the old address is gone; choose another one there. Use the same panel to open the HTTPS address, change it, see a startup error,
or disable access. If the panel shows **Update needed**, restart the background process
with the updated executable. On Windows, choose **Quit** in the Vilicus tray menu, then open
the updated executable.

On Linux, the gateway reads the desktop's settings from
`${XDG_CONFIG_HOME:-$HOME/.config}/vilicus` and stores its TLS identity and pairing cards under
`${XDG_STATE_HOME:-$HOME/.local/state}/vilicus/web`. On macOS, both default to
`~/Library/Application Support/vilicus` (`web/` for TLS identity and pairing cards).

The card also has a code for manual entry. A paired browser keeps a device signing key in
IndexedDB, so pairing survives restarts and updates. The updated browser app removes any
previously saved pairing code and uses it once to migrate the device. Browsers without device
key support use a session cookie and need the card again when that cookie expires or the
gateway restarts. To reset all phones enrolled here, stop the gateway, delete its pairing
card and restart. Keep the card and the gateway's identity file when updating.

## Use an HTTPS hostname

Keep the listener on a specific LAN or VPN IP. Each gateway can also use one HTTPS name
that you control. For example, to open `https://vilicus.example.com` on your phone:

1. Reserve the gateway's LAN address. Configure private DNS for the name on the LAN and
   VPN. Point it at a trusted reverse proxy, or at the gateway itself for direct HTTPS.
   Restrict access to your private networks, including on IPv6. Keep the service off the
   public internet.
2. Use a certificate for that name trusted by the phone. For a proxy, serve HTTPS on port
   443 and forward all paths to the gateway over verified HTTPS, for example
   `https://192.0.2.10:7780`. Trust the gateway's certificate on the proxy. Preserve the
   original `Host` (including any non-default port), `Origin` and `Authorization` headers,
   enable WebSocket upgrades and pass through `Sec-WebSocket-Protocol`. Disable caching.
   Vilicus ignores forwarded host headers. For direct HTTPS, install the certificate as
   described below and include the listener port in the URL unless it is 443.
3. While the gateway is running, open **Settings → Web UI → HTTPS hostname**, enter the
   full URL and click **Apply hostname**. Use only a DNS name and optional port, without a
   path. The equivalent CLI command is `vilicus web --origin https://vilicus.example.com`.
   The background process restarts the web listener. Running terminal sessions stay alive.
4. On the VPN, open `https://vilicus.example.com/api/challenge`. A quoted identifier
   confirms that the browser reached the gateway. Check for certificate warnings. Scan the
   refreshed pairing card and open a terminal to verify WebSockets. The browser needs to pair
   once at the new origin. Your existing IP bookmark and its pairing still work if the phone
   trusts the IP certificate.

The setting is stored separately in `web-origin` beside `web-listen`. Clear the field and
apply it, or run `vilicus web --clear-origin`, to return to IP-only access. Restart a
standalone gateway manually after changing the setting. Use a distinct name per gateway
and update all gateways before relying on failover from a hostname bookmark.

## One phone bookmark for multiple machines

Update the Vilicus background process on each Windows, macOS or Linux machine you want to serve the UI.
Join the machines to the same Vilicus network. On **each** machine, enable web access on its own
LAN or VPN address. Substitute that machine's reachable IP for the documentation address
in `vilicus web --enable 192.0.2.10:7780`. Use the installed executable's full path if needed.
The running background process picks this setting up within five seconds and starts the gateway
again at the next login. Use `vilicus web --disable` to stop the embedded gateway. Stop a
standalone `vilicus-web` on that address before enabling the embedded one. For a Windows
firewall rule, pass the installed **vilicus.exe** path to `scripts/allow-web.ps1`.

The phone must be able to reach each chosen address through the VPN and trust its HTTPS
certificate. For managed devices, provision a certificate valid for each gateway IP
and any DNS name served directly by the gateway, signed
by a CA trusted on the phone. The gateway reads the PEM certificate chain and its private key from
`identity-<IP>.pem` in the same directory as the pairing card (IPv6 colons become underscores).
Keep the private key on its gateway. Browser certificate-warning exceptions can prevent service
worker installation. After enabling a gateway, find its pairing card in
`%LOCALAPPDATA%\vilicus\web` or `${XDG_STATE_HOME:-$HOME/.local/state}/vilicus/web`.

Open any enabled gateway. Enter the pairing code from its card or from another connected
gateway in the same Vilicus network. Updated gateways automatically exchange card verifiers
over authenticated member connections. The gateway where you enter the code enrolls your phone.
Once synced, a backup can also verify the card while its issuer is offline. Disabling the
issuer’s Web UI or rotating its card withdraws the old code when the other gateways next sync.
Bookmark that gateway or add it to the home screen. **Web gateways** in
the session list shows the discovered addresses and the phone's ID. Wait for **Ready for failover**
beside a second gateway. Connected members appear automatically when their Web UI is running.
The readiness check confirms the backup accepted the phone's key over HTTPS.
The browser remembers a verified backup for up to 24 hours after its last successful
check, including across reloads while that computer is asleep. Updated gateways
tell the browser when a member leaves or disables Web UI so it can forget that backup sooner.
If the current gateway goes offline, the phone can open that same bookmark from its cached UI,
reconnect through another member, and reattach to the session. The machine hosting the session
must still be running.

On slow connections the phone allows up to 12 seconds for pairing, a session list refresh
or a terminal authentication request. If the current gateway takes longer than two seconds
to return the session list, the phone also asks backups and uses the first successful result.
An immediate failure starts those requests right away. Pairing codes and terminal input
are never sent to multiple gateways by this retry logic.

Unsent drafts are saved on this browser. Check the terminal after an interrupted send before
sending again. Clearing this site's browser data removes the offline UI, drafts and pairing.

To revoke one phone, run `vilicus web --devices IP:PORT` and
`vilicus web --revoke IP:PORT PHONE_ID` on the gateway where it paired. Revocation reaches other
gateways through their authenticated helper connections. If that gateway is offline, run the
revoke command on each reachable gateway that learned the key. An isolated gateway retains its
last known device list until it reconnects or you revoke the device there.

The session list groups projects across machines. Choose **Group by → Machine** for the
per-machine view. Claude sessions show their reported activity, including **Waiting for you**,
**Working**, and **Stuck**. Tap a session to open its terminal and scrollback. **Send**
types the draft and presses Enter. **Tools** holds **Type only** and terminal keys such
as Esc and Ctrl+C. On a phone, press and hold a word in the terminal to select it.
You can also open **Tools → Select text** to freeze the terminal in place. On a phone,
tap the first and last characters to select a range, including across wrapped lines or
scrollback. Tap **Copy**, then **Done** to resume live output. Leaving the page
detaches the viewer. Reopening it restores the current
screen. Terminal assets (xterm.js 6.0.0) are bundled in the executable.

## Send and fetch files

- **Attach files** (the paperclip beside the message box) uploads photos and other files to the
  session's computer. On a desktop browser you can also drop them on the page or paste them. They
  go where the [desktop window](projects-and-terminals.md) puts dropped files:
  `upload/<session name>/` in the project's folder, never replacing a file. Their full paths are
  added to your message, so nothing is sent before you tap **Send**.
- **Download a file** the terminal names: press and hold its path, then tap **Download**. For a
  path that is hard to select, use **Tools → Download file…** and type it. Relative paths are
  looked up in the session's last recorded folder, then in the one it started in. If there is no
  such file, **Change path** lets you correct it. On an iPhone or iPad, tap **Save** when the file
  is ready and choose where to keep it.
- A bar above the message box shows progress with **Cancel**. After an interruption, such as a
  locked phone, choose **Retry**: the file starts over, and no partial file is left behind.
- Downloads are limited to 200 MB, because the browser holds the file in memory until it is saved.
  Folders can't be uploaded. The gateway needs a Vilicus version with this feature, and the
  session's computer 0.6.0 or newer.

If Windows Firewall blocks the phone, use an administrator PowerShell on the gateway PC.
Replace the example addresses below with the gateway IP and the phone's source address
as seen by the PC (the VPN router's LAN address if it performs source NAT).

```powershell
.\scripts\allow-web.ps1 -ListenAddress 192.0.2.10 -RemoteAddress 198.51.100.7 -Executable .\target\release\vilicus.exe
```

The rule admits TCP on the chosen address and port for this executable and source.
The script also disables a Windows-generated inbound TCP block for that executable if present.
For a foreground gateway, run `vilicus web IP:PORT` in a terminal.
