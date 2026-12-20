use std::{
    ffi::OsStr,
    fs::{File, OpenOptions, TryLockError},
    io::{self, Read, Seek, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process,
};

// Closing the file releases the lock. Never unlink it, since another process
// could then lock a different inode at the same path.
pub(super) fn acquire(label: &str) -> io::Result<File> {
    acquire_at(&lock_path()?, label)
}

fn lock_path() -> io::Result<PathBuf> {
    // Use the same directory even when terminals have different TMPDIR values.
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SAFETY: The buffer is writable for the supplied size, including the trailing NUL.
    let size = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    if size > buffer.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    let directory = OsStr::from_bytes(&buffer[..size - 1]);
    Ok(Path::new(directory).join("dev.btpipe.lock"))
}

fn acquire_at(path: &Path, label: &str) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let holder = holder_details(&mut file).unwrap_or_default();
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("another btpipe instance is already running{holder}"),
            ));
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    file.set_len(0)?;
    file.rewind()?;
    writeln!(file, "{label} {}", process::id())?;
    file.flush()?;
    Ok(file)
}

// A contender can arrive while the holder is still writing its metadata.
fn holder_details(file: &mut File) -> Option<String> {
    file.rewind().ok()?;
    let mut metadata = String::new();
    file.read_to_string(&mut metadata).ok()?;
    let mut fields = metadata.split_whitespace();
    let label = fields.next()?;
    let pid = fields.next()?.parse::<u32>().ok()?;
    fields
        .next()
        .is_none()
        .then(|| format!(" ({label}, pid {pid})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contention_preserves_the_holder_until_close() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("dev.btpipe.lock");
        let holder = acquire_at(&path, "stream")?;
        let pid = process::id();
        for label in ["probe", "test"] {
            let Err(error) = acquire_at(&path, label) else {
                panic!("a second instance acquired the lock");
            };
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(
                error.to_string(),
                format!("another btpipe instance is already running (stream, pid {pid})")
            );
        }
        drop(holder);
        assert!(path.is_file());
        let _next = acquire_at(&path, "tui")?;
        assert_eq!(std::fs::read_to_string(path)?, format!("tui {pid}\n"));
        Ok(())
    }

    #[test]
    fn contention_with_missing_or_invalid_metadata_still_reports_a_conflict() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("dev.btpipe.lock");
        let mut holder = File::create(&path)?;
        holder.try_lock()?;
        for metadata in ["", "stream invalid\n"] {
            holder.write_all(metadata.as_bytes())?;
            let Err(error) = acquire_at(&path, "tui") else {
                panic!("a second instance acquired the lock");
            };
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(
                error.to_string(),
                "another btpipe instance is already running"
            );
        }
        Ok(())
    }

    #[test]
    fn spawned_child_does_not_keep_the_lock_alive() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("dev.btpipe.lock");
        let holder = acquire_at(&path, "tui")?;
        let mut child = process::Command::new("/bin/sleep").arg("5").spawn()?;
        drop(holder);
        let next = acquire_at(&path, "stream");
        let running = child.try_wait()?.is_none();
        child.kill()?;
        child.wait()?;
        assert!(running, "child exited before the lock was reacquired");
        next?;
        Ok(())
    }

    #[test]
    fn default_path_is_in_the_user_temp_directory() -> io::Result<()> {
        let path = lock_path()?;
        assert!(path.parent().is_some_and(Path::is_dir));
        assert!(path.ends_with("dev.btpipe.lock"));
        Ok(())
    }
}
