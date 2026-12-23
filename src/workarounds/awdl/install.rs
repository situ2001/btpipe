use super::{SOCKET, client};
use crate::admin;
use std::{
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

const HELPER: &str = "/Library/PrivilegedHelperTools/dev.btpipe.awdl";
const PLIST: &str = "/Library/LaunchDaemons/dev.btpipe.awdl.plist";
const CONTENTS: &str = include_str!("dev.btpipe.awdl.plist");
const PROMPT: &str = "btpipe needs administrator access to manage its AWDL helper.";

const INSTALL: &str = r#"
set -eu
helper=$1
plist=$2
source=$4
expected=$5
contents=$6
/bin/mkdir -p "${helper%/*}" "${plist%/*}"
stage=$(/usr/bin/mktemp -d "${helper%/*}/.btpipe.XXXXXXXX")
trap '/bin/rm -rf "$stage"' EXIT

# Copy only the file contents. Never inherit links or ACLs from the caller.
/bin/cat "$source" > "$stage/helper"
/usr/sbin/chown root:wheel "$stage/helper"
/bin/chmod 0755 "$stage/helper"
actual=$(/usr/bin/shasum -a 256 < "$stage/helper")
if [ "$actual" != "$expected" ]; then
    echo "btpipe changed during authorization. Please try again." >&2
    exit 1
fi
printf '%s' "$contents" > "$stage/daemon.plist"
/usr/sbin/chown root:wheel "$stage/daemon.plist"
/bin/chmod 0644 "$stage/daemon.plist"
/bin/mv -f "$stage/helper" "$helper"
/bin/mv -f "$stage/daemon.plist" "$plist"
"#;

const RESTART: &str = r#"
set -eu
/bin/launchctl bootout system/dev.btpipe.awdl 2>/dev/null || true
/bin/rm -f "$3"
/bin/launchctl bootstrap system "$2"
"#;

const UNINSTALL: &str = r#"
set -eu
/bin/launchctl bootout system/dev.btpipe.awdl 2>/dev/null || true
/bin/rm -f "$2" "$1" "$3"
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Install,
    Update,
    Restart,
    Uninstall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    NotInstalled,
    UpdateAvailable,
    Stopped,
    Ready,
}

fn installed_file(path: &str, mode: u32) -> io::Result<Option<bool>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(
            info.is_file() && info.uid() == 0 && info.gid() == 0 && info.mode() & 0o7777 == mode,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn status() -> io::Result<Status> {
    match (
        installed_file(HELPER, 0o755)?,
        installed_file(PLIST, 0o644)?,
    ) {
        (None, None) => Ok(Status::NotInstalled),
        (Some(true), Some(true)) if fs::read(PLIST)? == CONTENTS.as_bytes() => {
            Ok(match client::ping(Path::new(SOCKET)) {
                Ok(true) => Status::Ready,
                Ok(false) => Status::UpdateAvailable,
                Err(_) => Status::Stopped,
            })
        }
        _ => Ok(Status::UpdateAvailable),
    }
}

// Pin the selected executable across the authorization prompt. Only the socket
// protocol determines compatibility with a running helper.
fn install() -> io::Result<()> {
    let source = env::current_exe()?;
    let digest = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .stdin(fs::File::open(&source)?)
        .output()?;
    if !digest.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&digest.stderr).into_owned(),
        ));
    }
    let expected = String::from_utf8_lossy(&digest.stdout);
    admin::run(
        PROMPT,
        "AWDL helper setup",
        &format!("{INSTALL}{RESTART}"),
        &[
            HELPER.as_ref(),
            PLIST.as_ref(),
            SOCKET.as_ref(),
            source.as_ref(),
            expected.trim_end().as_ref(),
            CONTENTS.as_ref(),
        ],
    )
}

pub(crate) fn apply(action: Action) -> io::Result<()> {
    match action {
        Action::Install | Action::Update => install()?,
        Action::Restart => admin::run(
            PROMPT,
            "AWDL helper restart",
            RESTART,
            &[HELPER.as_ref(), PLIST.as_ref(), SOCKET.as_ref()],
        )?,
        Action::Uninstall => {
            return admin::run(
                PROMPT,
                "AWDL helper uninstall",
                UNINSTALL,
                &[HELPER.as_ref(), PLIST.as_ref(), SOCKET.as_ref()],
            );
        }
    }

    // The first status query asks launchd to start the helper.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match status()? {
            Status::Ready => return Ok(()),
            Status::UpdateAvailable => {
                return Err(io::Error::other("The AWDL helper needs an update."));
            }
            _ if Instant::now() >= deadline => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "The AWDL helper did not start.",
                ));
            }
            _ => thread::sleep(Duration::from_millis(200)),
        }
    }
}
