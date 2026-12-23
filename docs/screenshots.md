# Retaking the README screenshots

The screenshots in `assets/screenshots/` show one session on the desktop and on a paired phone.
They use only throwaway data: no real profile, machine name, pairing or phone.

1. **A disposable desktop.** In PowerShell, set a neutral machine name and start the onboarding
   test window (see [development](development.md#testing-first-run-onboarding)):

   ```powershell
   $env:COMPUTERNAME = 'Workstation'
   vilicus test-onboarding
   ```

   Its settings live in a fresh `%TEMP%\vilicus-onboarding-*` folder, and its background part
   listens on a private loopback port written to that folder's `helper.toml`. Press **Continue
   to Vilicus**, then create the projects and tasks (the README uses a "Vilicus" project with
   `cargo test` and `cargo clippy` sessions under "Unit tests", and a one-task "Docs site").

2. **A disposable web gateway** for that desktop. Point `APPDATA` and `LOCALAPPDATA` at an
   empty folder, copy the test folder's `helper.toml` into `<folder>\roam\vilicus\`, and run a
   foreground gateway on loopback:

   ```powershell
   $env:APPDATA = "$tmp\roam"; $env:LOCALAPPDATA = "$tmp\local"
   vilicus web 127.0.0.1:7781
   ```

   It writes its pairing card to `$tmp\local\vilicus\web\pair-127.0.0.1-7781.html`.

3. **A disposable phone.** Open `https://127.0.0.1:7781/#pair=<code from the card>` in a
   browser with a fresh profile and a phone-sized viewport (the README's were taken with
   headless Edge at 390×844, scale 2, through the DevTools protocol, with
   `--ignore-certificate-errors` for the loopback certificate). The link pairs the browser
   with the card's code, exactly as scanning the card's QR code does on a phone. Open the same
   session as on the desktop.

4. Capture the desktop window (crop the native title bar, which says "Onboarding test") and the
   browser, then close the gateway, the browser and the test window and delete the temporary
   folders.

This shows the real pairing and handoff flow, but not a real phone's browser: check iOS Safari
and Android Chrome by hand (see [platforms](platforms.md)).

## OpenTelemetry traces

With Docker running and Node.js installed, run these commands from the repository root.

```sh
cd scripts/tests
npm ci
npm run screenshots
```

The test exports spans to a temporary Jaeger instance. Playwright opens the
verified traces in Chromium and saves screenshots to `target/otel-screenshots/`.
The `fake_claude` scenario shows delivery, failed submission and startup timeout.
Where the test runs the diagnostic scenario, it captures a single diagnostic span.

To refresh the README, copy `vilicus.message.delivered.png` to `assets/screenshots/otel-trace.png`.
