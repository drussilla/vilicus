//! Which shell sessions run in, and its command line.

#[cfg(windows)]
use std::path::PathBuf;

#[cfg(windows)]
const PWSH: &str = r"C:\Program Files\PowerShell\7\pwsh.exe";

/// PowerShell 7 if installed (including the Microsoft Store alias), else Windows PowerShell.
#[cfg(windows)]
pub fn default_shell() -> String {
    let store_alias = std::env::var_os("LOCALAPPDATA")
        .map(|local| PathBuf::from(local).join(r"Microsoft\WindowsApps\pwsh.exe"));
    // symlink_metadata: the Store alias is a reparse point that metadata() can't follow.
    [Some(PathBuf::from(PWSH)), store_alias]
        .into_iter()
        .flatten()
        .find(|p| std::fs::symlink_metadata(p).is_ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe")
        })
}

/// PowerShell's current location is per runspace. Keep the profile's location handler
/// (or prompt on Windows PowerShell 5) and remember only filesystem locations.
#[cfg(windows)]
pub(crate) fn track_directory(file: &std::path::Path, command: &str) -> String {
    let file = crate::claude::quoted(&file.to_string_lossy());
    format!(
        r#"$global:VilicusSaveDirectory = {{
        try {{
            $loc = Get-Location
            if ($loc.Provider.Name -eq 'FileSystem' -and $loc.ProviderPath -cne $global:VilicusLastDirectory) {{
                $file = {file}
                $tmp = $file + '.tmp'
                [IO.File]::WriteAllText($tmp, $loc.ProviderPath)
                if ([IO.File]::Exists($file)) {{
                    [IO.File]::Replace($tmp, $file, [System.Management.Automation.Language.NullString]::Value)
                }} else {{
                    [IO.File]::Move($tmp, $file)
                }}
                $global:VilicusLastDirectory = $loc.ProviderPath
            }}
        }} catch {{}}
    }}
    if ($ExecutionContext.InvokeCommand.PSObject.Properties['LocationChangedAction']) {{
        # Delegates have no `+` in PowerShell: `+=` throws once the profile (e.g. direnv) set a handler.
        $ExecutionContext.InvokeCommand.LocationChangedAction = [Delegate]::Combine($ExecutionContext.InvokeCommand.LocationChangedAction, [System.EventHandler[System.Management.Automation.LocationChangedEventArgs]]{{ & $global:VilicusSaveDirectory }})
    }} else {{
        $global:VilicusOriginalPrompt = (Get-Item Function:prompt).ScriptBlock
        function global:prompt {{ & $global:VilicusSaveDirectory; & $global:VilicusOriginalPrompt }}
    }}
    & $global:VilicusSaveDirectory
    {command}"#
    )
}

/// Arguments that start `shell` running `command`, or a plain prompt when the command is blank.
/// Every supported shell is a PowerShell, so the arguments don't depend on `_shell`.
#[cfg(windows)]
pub fn shell_args(_shell: &str, command: &str) -> Vec<String> {
    let mut args = vec!["-NoLogo".to_string()];
    let command = command.trim();
    if !command.is_empty() {
        args.extend(["-NoExit", "-Command", command].map(String::from));
    }
    args
}

#[cfg(all(test, windows))]
mod tests {
    /// The profile (direnv) already set a location handler: tracking chains onto it, no error.
    #[test]
    fn tracking_keeps_a_profile_location_handler() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cwd");
        let target = dir.path().to_string_lossy().into_owned();
        let profile = "$ExecutionContext.InvokeCommand.LocationChangedAction = \
            [EventHandler[System.Management.Automation.LocationChangedEventArgs]]{ $global:ProfileRan = 1 }";
        let command = format!(
            "Set-Location -LiteralPath '{target}'; if (-not $global:ProfileRan) {{ throw 'profile handler lost' }}"
        );
        let script = format!("{profile}\n{}", super::track_directory(&file, &command));
        let out = std::process::Command::new(super::default_shell())
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && stderr.is_empty(), "{stderr}");
        // PowerShell can expand an 8.3 alias in the temp directory.
        let recorded = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            std::fs::canonicalize(recorded).unwrap(),
            dir.path().canonicalize().unwrap()
        );
    }
}

#[cfg(unix)]
pub fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") && std::path::Path::new("/bin/zsh").exists() {
                "/bin/zsh".into()
            } else {
                "/bin/sh".into()
            }
        })
}

#[cfg(unix)]
pub fn shell_args(shell: &str, command: &str) -> Vec<String> {
    if !command.trim().is_empty() {
        return vec!["-c".into(), command.into()];
    }
    #[cfg(target_os = "macos")]
    if matches!(
        std::path::Path::new(shell)
            .file_name()
            .and_then(|name| name.to_str()),
        Some("zsh" | "bash" | "sh" | "fish" | "ksh")
    ) {
        return vec!["-l".into()];
    }
    let _ = shell;
    Vec::new()
}
