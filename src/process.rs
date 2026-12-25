//! Leaf internal module: single source of truth for child temp-path
//! normalization, owned temp-dir lifecycle, and process containment.
//!
//! Depends only on `std`, `tokio`, `tempfile`, `process_wrap`, and
//! (`#[cfg(unix)]`) `nix`; it MUST NOT import any other `crate::*` module.
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use process_wrap::tokio::JobObject;
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tempfile::TempDir;

// PyInstaller's Windows bootloader cannot create its extraction directories
// beneath a verbatim (\\?\) TEMP path returned by canonicalize(). Keep the
// canonical path for ownership checks, but supply Win32 syntax to the child.
pub(crate) fn normalize_child_temp_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(local) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(local);
        }
    }
    path.to_owned()
}

// Builds a prefixed owned TempDir in `parent` (or the system temp dir).
pub(crate) fn create_owned_temp_dir(parent: Option<&Path>, prefix: &str) -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    match parent {
        Some(parent) => builder.tempdir_in(parent),
        None => builder.tempdir(),
    }
}

// On failure the directory is preserved (never deleted) and its path is
// surfaced for reporting.
pub(crate) fn close_temp_dir(temp: TempDir) -> Result<(), (PathBuf, io::Error)> {
    let path = temp.path().to_path_buf();
    temp.close().map_err(|e| (path, e))
}

// KillOnDrop is a last resort; ProcessGroup::leader() (Unix) / JobObject
// (Windows) contain the whole child tree so termination covers descendants.
pub(crate) fn wrap_contained(command: &mut CommandWrap) {
    command.wrap(KillOnDrop);
    #[cfg(unix)]
    command.wrap(ProcessGroup::leader());
    #[cfg(windows)]
    command.wrap(JobObject);
}

#[cfg(unix)]
fn is_esrch(error: &io::Error) -> bool {
    error.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32)
}

#[cfg(unix)]
pub(crate) fn child_pgid(child: &dyn ChildWrapper) -> Option<i32> {
    child.id().and_then(|id| i32::try_from(id).ok())
}

// Polls killpg until the group is gone (ESRCH), backing off adaptively
// (1 -> 2 -> 4 -> 8 -> 16 -> 20 ms) so fast exits return quickly while
// stragglers still get a 20 ms ceiling.
#[cfg(unix)]
pub(crate) async fn wait_for_group(pgid: i32) -> io::Result<()> {
    use std::time::Duration;

    use nix::{errno::Errno, sys::signal::killpg, unistd::Pid};

    let mut backoff = Duration::from_millis(1);
    loop {
        match killpg(Pid::from_raw(pgid), None) {
            Err(Errno::ESRCH) => return Ok(()),
            Err(e) => return Err(e.into()),
            Ok(()) => {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_millis(20));
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn send_sigterm_ignoring_esrch(child: &mut dyn ChildWrapper) -> io::Result<()> {
    match child.signal(nix::sys::signal::Signal::SIGTERM as i32) {
        Err(e) if is_esrch(&e) => Ok(()),
        other => other,
    }
}

#[cfg(unix)]
pub(crate) fn start_kill_ignoring_esrch(child: &mut dyn ChildWrapper) -> io::Result<()> {
    match child.start_kill() {
        Err(e) if is_esrch(&e) => Ok(()),
        other => other,
    }
}

#[cfg(not(unix))]
pub(crate) fn start_kill_ignoring_esrch(child: &mut dyn ChildWrapper) -> io::Result<()> {
    child.start_kill()
}

// Call only after a successful start_kill or graceful exit: the wrapper wait
// can otherwise start an uncancellable blocking group/job reaper
// (process-lifecycle.md §7).
pub(crate) async fn wait_reaped(
    child: &mut dyn ChildWrapper,
    #[cfg(unix)] pgid: i32,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        child.inner_mut().wait().await?;
        wait_for_group(pgid).await
    }
    #[cfg(not(unix))]
    {
        child.wait().await.map(|_| ())
    }
}
