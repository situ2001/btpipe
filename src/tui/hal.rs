use crate::audio::capture::Input;
use crate::hal_protocol::DRIVER_BUNDLE_ID;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

const HAL_DIRECTORY: &str = "/Library/Audio/Plug-Ins/HAL";
const BUNDLE_NAME: &str = "BTPipeOutput.driver";
const DRIVER_ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/BTPipeOutput.driver.zip"));
const DRIVER_CDHASH: &str = include_str!(concat!(env!("OUT_DIR"), "/BTPipeOutput.cdhash"));
// Capture PIDs after authorization, immediately before signaling the daemon.
// A successful plug-in lookup is ambiguous while the previous host is alive.
const RELOAD_COMMAND: &str = r#"
set -eu
old_pids=$(/usr/bin/pgrep -x coreaudiod) || [ "$?" -eq 1 ]
/usr/bin/killall coreaudiod || true
remaining=40
for pid in $old_pids; do
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$remaining" -eq 0 ]; then
            echo "Timed out waiting for coreaudiod to exit." >&2
            exit 1
        fi
        /bin/sleep 0.2
        remaining=$((remaining - 1))
    done
done
"#;
const INSTALL_COMMAND: &str = r#"
set -eu
destination=$1
source=$2
requirement=$3
directory=${destination%/*}
/bin/mkdir -p "$directory"
# Publish the bundle only after verifying a copy the calling user cannot modify.
stage=$(/usr/bin/mktemp -d "$directory/.btpipe.XXXXXXXX")
trap '/bin/rm -rf "$stage"' EXIT
bundle=$stage/${destination##*/}
/usr/bin/ditto --noacl "$source" "$bundle"
/usr/sbin/chown -Rh root:wheel "$bundle"
/bin/chmod -R a-s,go-w "$bundle"
/usr/bin/codesign --verify --strict --test-requirement "$requirement" "$bundle"
/bin/rm -rf "$destination"
/bin/mv "$bundle" "$destination"
"#;
const UNINSTALL_COMMAND: &str = r#"
set -eu
destination=$1
/bin/rm -rf "$destination"
"#;
const AUTHORIZE: &str = r#"
on run argv
    set commandText to "set --"
    repeat with shellArgument in rest of argv
        set commandText to commandText & " " & quoted form of (contents of shellArgument)
    end repeat
    do shell script (commandText & linefeed & item 1 of argv) with prompt "btpipe needs administrator access to manage its Core Audio output driver." with administrator privileges
end run
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HalStatus {
    NotInstalled { loaded: bool },
    UpdateAvailable { loaded: bool },
    NeedsReload,
    Ready,
}

impl HalStatus {
    pub(super) fn menu_label(self) -> &'static str {
        match self {
            Self::NotInstalled { .. } => "Not installed",
            Self::UpdateAvailable { .. } => "Update",
            Self::NeedsReload => "Reload",
            Self::Ready => "Ready",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HalAction {
    Install,
    Update,
    Reload,
    Uninstall,
}

impl HalAction {
    pub(super) fn progress_label(self) -> &'static str {
        match self {
            Self::Install => "Installing driver...",
            Self::Update => "Updating driver...",
            Self::Reload => "Reloading Core Audio...",
            Self::Uninstall => "Uninstalling driver...",
        }
    }

    pub(super) fn success_notice(self) -> &'static str {
        match self {
            Self::Install => "HAL driver installed.",
            Self::Update => "HAL driver updated.",
            Self::Reload => "Core Audio reloaded.",
            Self::Uninstall => "HAL driver uninstalled.",
        }
    }

    pub(super) fn declined_notice(self) -> &'static str {
        match self {
            Self::Install => {
                "Administrator authorization declined. Switch Audio input to Process Tap to stream without HAL."
            }
            Self::Update => {
                "Administrator authorization declined. Keeping the installed HAL driver."
            }
            Self::Reload => "Administrator authorization declined. Core Audio was not reloaded.",
            Self::Uninstall => "Administrator authorization declined. HAL driver was not removed.",
        }
    }

    fn failure_subject(self) -> &'static str {
        match self {
            Self::Install => "HAL install",
            Self::Update => "HAL update",
            Self::Reload => "Core Audio reload",
            Self::Uninstall => "HAL uninstall",
        }
    }
}

fn driver_path() -> PathBuf {
    Path::new(HAL_DIRECTORY).join(BUNDLE_NAME)
}

fn is_installed() -> io::Result<bool> {
    match fs::symlink_metadata(driver_path()) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_loaded() -> io::Result<bool> {
    match Input::Hal.preflight() {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn status() -> io::Result<HalStatus> {
    let loaded = is_loaded()?;
    if !is_installed()? {
        return Ok(HalStatus::NotInstalled { loaded });
    }

    if !signature_check(&driver_path(), &bundled_driver_requirement())?
        .status
        .success()
    {
        return Ok(HalStatus::UpdateAvailable { loaded });
    }
    Ok(if loaded {
        HalStatus::Ready
    } else {
        HalStatus::NeedsReload
    })
}

fn unpack_driver() -> io::Result<tempfile::TempDir> {
    let stage = tempfile::tempdir()?;
    let archive = stage.path().join("BTPipeOutput.driver.zip");
    fs::write(&archive, DRIVER_ARCHIVE)?;
    let output = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(archive)
        .arg(stage.path())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Could not unpack {BUNDLE_NAME} ({})",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(stage)
}

fn signature_check(bundle: &Path, requirement: &str) -> io::Result<std::process::Output> {
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", "--test-requirement", requirement])
        .arg(bundle)
        .output()
}

fn verify(bundle: &Path, requirement: &str) -> io::Result<()> {
    let output = signature_check(bundle, requirement)?;
    if !output.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Could not verify {} ({})",
                bundle.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(())
}

fn driver_requirement() -> String {
    let bundle_id = DRIVER_BUNDLE_ID.to_string_lossy();
    format!(
        "=identifier \"{bundle_id}\" and info[CFBundleIdentifier] = \"{bundle_id}\" and info[CFBundleExecutable] = \"BTPipeOutput\""
    )
}

fn bundled_driver_requirement() -> String {
    let identity = driver_requirement();
    let hash = DRIVER_CDHASH.trim_end();
    format!("{identity} and cdhash H\"{hash}\"")
}

pub(super) fn apply(action: HalAction) -> io::Result<()> {
    let destination = driver_path();
    let mut command = Command::new("/usr/bin/osascript");
    command.args(["-e", AUTHORIZE, "--"]);
    let stage;
    match action {
        HalAction::Install | HalAction::Update => {
            stage = unpack_driver()?;
            let source = stage.path().join(BUNDLE_NAME);
            // Both verification steps require the same signed build across the authorization dialog.
            let requirement = bundled_driver_requirement();
            verify(&source, &requirement)?;
            command
                .arg(format!("{INSTALL_COMMAND}{RELOAD_COMMAND}"))
                .arg(&destination)
                .arg(source)
                .arg(requirement);
        }
        HalAction::Reload => {
            verify(&destination, &driver_requirement())?;
            command.arg(RELOAD_COMMAND);
        }
        HalAction::Uninstall => {
            command
                .arg(format!("{UNINSTALL_COMMAND}{RELOAD_COMMAND}"))
                .arg(&destination);
        }
    }

    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(classify_osascript_error(action, &stderr));
    }

    let should_be_loaded = action != HalAction::Uninstall;
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        // A failed query during restart does not establish that the plug-in is absent.
        let loaded = is_loaded();
        if matches!(&loaded, Ok(value) if *value == should_be_loaded) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            loaded?;
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        if should_be_loaded {
            "Core Audio did not load the btpipe Output driver after restarting."
        } else {
            "btpipe Output is still loaded after uninstalling the driver."
        },
    ))
}

fn classify_osascript_error(action: HalAction, stderr: &str) -> io::Error {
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
    io::Error::other(format!("{} failed ({trimmed})", action.failure_subject()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_macos_authorization_declines_and_denials() {
        let canceled = classify_osascript_error(
            HalAction::Install,
            "42:110: execution error: User canceled. (-128)\n",
        );
        assert_eq!(canceled.kind(), io::ErrorKind::Interrupted);

        let auth_canceled = classify_osascript_error(
            HalAction::Update,
            "execution error: Authorization canceled. (-60006)",
        );
        assert_eq!(auth_canceled.kind(), io::ErrorKind::Interrupted);

        let denied = classify_osascript_error(
            HalAction::Uninstall,
            "execution error: Authorization denied. (-60005)",
        );
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);

        let no_gui = classify_osascript_error(
            HalAction::Reload,
            "execution error: Interaction not allowed. (-60007)",
        );
        assert_eq!(no_gui.kind(), io::ErrorKind::PermissionDenied);

        let other = classify_osascript_error(HalAction::Install, "ditto: permission error");
        assert_eq!(other.kind(), io::ErrorKind::Other);
        assert!(other.to_string().contains("HAL install failed"));
    }
}
