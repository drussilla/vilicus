use std::process::Command;

// An explicit collector URL does not prevent the SDK reading headers, compression
// and other settings from the environment. Keep the parent test process intact.
pub fn test_command(test: &str) -> Command {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", test, "--nocapture"]);
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("OTEL_")
        {
            child.env_remove(name);
        }
    }
    child
}
