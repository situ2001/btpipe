use std::{ffi::OsStr, io, process::Command};

const AUTHORIZE: &str = r#"
on run argv
    set promptText to item 1 of argv
    set argv to rest of argv
    set commandText to "set --"
    repeat with shellArgument in rest of argv
        set commandText to commandText & " " & quoted form of (contents of shellArgument)
    end repeat
    do shell script (commandText & linefeed & item 1 of argv) with prompt promptText with administrator privileges
end run
"#;

pub(crate) fn run(
    prompt: &str,
    subject: &str,
    script: &str,
    arguments: &[&OsStr],
) -> io::Result<()> {
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", AUTHORIZE, "--", prompt, script])
        .args(arguments)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_osascript_error(subject, &stderr));
    }
    Ok(())
}

fn classify_osascript_error(subject: &str, stderr: &str) -> io::Error {
    let trimmed = stderr.trim();
    if trimmed.ends_with("(-128)") || trimmed.ends_with("(-60006)") {
        return io::Error::new(
            io::ErrorKind::Interrupted,
            "Administrator authorization was not granted.",
        );
    }
    if trimmed.ends_with("(-60005)") {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Administrator authorization denied. An administrator account is required.",
        );
    }
    if trimmed.ends_with("(-60007)") {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Administrator prompt is unavailable in this session.",
        );
    }
    if trimmed.ends_with("(-1743)") {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            "macOS Automation permission is required to request administrator access.",
        );
    }
    io::Error::other(format!("{subject} failed ({trimmed})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_macos_authorization_declines_and_denials() {
        let canceled = classify_osascript_error(
            "HAL install",
            "42:110: execution error: User canceled. (-128)\n",
        );
        assert_eq!(canceled.kind(), io::ErrorKind::Interrupted);

        let auth_canceled = classify_osascript_error(
            "HAL update",
            "execution error: Authorization canceled. (-60006)",
        );
        assert_eq!(auth_canceled.kind(), io::ErrorKind::Interrupted);

        let denied = classify_osascript_error(
            "HAL uninstall",
            "execution error: Authorization denied. (-60005)",
        );
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);

        let no_gui = classify_osascript_error(
            "HAL reload",
            "execution error: Interaction not allowed. (-60007)",
        );
        assert_eq!(no_gui.kind(), io::ErrorKind::PermissionDenied);

        let other = classify_osascript_error("HAL install", "ditto: permission error");
        assert_eq!(other.kind(), io::ErrorKind::Other);
        assert!(other.to_string().contains("HAL install failed"));
    }
}
