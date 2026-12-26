use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    process::{Command, Stdio},
};

#[cfg(target_os = "macos")]
pub fn open(folder: &Path) -> io::Result<()> {
    if !folder.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Project folder does not exist.",
        ));
    }
    if let Some(configured) = std::env::var_os("VILICUS_TERMINAL").filter(|value| !value.is_empty())
    {
        let is_bundle = Path::new(&configured)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        if !is_bundle {
            match launch(&configured, folder) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                result => return result,
            }
        }
        return open_macos_app(&configured, folder);
    }
    open_macos_app(OsStr::new("Terminal"), folder)
}

#[cfg(target_os = "macos")]
fn open_macos_app(app: &OsStr, folder: &Path) -> io::Result<()> {
    let status = Command::new("/usr/bin/open")
        .arg("-a")
        .arg(app)
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Could not open terminal application {:?}.", app),
        ))
    }
}

#[cfg(not(target_os = "macos"))]
pub fn open(folder: &Path) -> io::Result<()> {
    let configured = std::env::var_os("VILICUS_TERMINAL").filter(|value| !value.is_empty());
    let desktop = std::env::var_os("TERMINAL");
    let terminals = [
        desktop,
        Some("xdg-terminal-exec".into()),
        Some("x-terminal-emulator".into()),
        Some("ghostty".into()),
        Some("kitty".into()),
        Some("alacritty".into()),
        Some("foot".into()),
        Some("konsole".into()),
        Some("gnome-terminal".into()),
        Some("xfce4-terminal".into()),
        Some("xterm".into()),
    ];
    if let Some(executable) = configured {
        return launch(&executable, folder);
    }
    for executable in terminals
        .into_iter()
        .flatten()
        .filter(|value| !value.is_empty())
    {
        match launch(&executable, folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && folder.is_dir() => {}
            result => return result,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No terminal emulator found. Set VILICUS_TERMINAL to its executable.",
    ))
}

fn launch(executable: &OsStr, folder: &Path) -> io::Result<()> {
    // Desktop launchers that reuse a running terminal need the working directory explicitly.
    let executable = Path::new(executable);
    let mut command = Command::new(executable);
    let option = |prefix: &str| {
        let mut argument = OsString::from(prefix);
        argument.push(folder);
        argument
    };
    match executable.file_name().and_then(OsStr::to_str) {
        Some("xdg-terminal-exec") => {
            command.arg(option("--dir="));
        }
        Some("gnome-terminal" | "xfce4-terminal" | "ghostty") => {
            command.arg(option("--working-directory="));
        }
        Some("konsole") => {
            command.arg("--workdir").arg(folder);
        }
        _ => {}
    }
    let mut child = command
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn starts_terminal_in_project_folder() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("test terminal");
        let project = temp.path().join("project with spaces and 'quotes'");
        fs::create_dir(&project).unwrap();
        fs::write(&executable, "#!/bin/sh\npwd > terminal-directory.tmp\nmv terminal-directory.tmp terminal-directory\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        launch(executable.as_os_str(), &project).unwrap();
        let marker = project.join("terminal-directory");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.is_file() {
            assert!(
                Instant::now() < deadline,
                "terminal did not launch in {project:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            fs::canonicalize(fs::read_to_string(marker).unwrap().trim_end()).unwrap(),
            fs::canonicalize(&project).unwrap()
        );
    }
}
