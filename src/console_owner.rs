use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{OpenProcess, WaitForSingleObject},
};

/// Watch only the console that created this daemon, never its child applications.
pub struct ConsoleOwner(OwnedHandle);

impl ConsoleOwner {
    pub fn open(pid: u32) -> io::Result<Self> {
        // SYNCHRONIZE is sufficient to wait for process termination.
        let handle = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    pub fn exited(&self) -> io::Result<bool> {
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub async fn wait(&self) -> io::Result<()> {
        while !self.exited()? {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_flag_is_explicit_and_standalone_daemon_stays_independent() {
        use clap::Parser;
        use deskdive::cli::Cli;
        let standalone = Cli::try_parse_from(["deskdive", "daemon", "run"]).unwrap();
        assert_eq!(standalone.ui_owner_pid, None);
        let owned = Cli::try_parse_from([
            "deskdive", "--ui-owner-pid", "123", "daemon", "run",
        ])
        .unwrap();
        assert_eq!(owned.ui_owner_pid, Some(123));
    }

    #[test]
    fn running_console_does_not_request_shutdown() {
        let owner = ConsoleOwner::open(std::process::id()).unwrap();
        assert!(!owner.exited().unwrap());
    }

    #[tokio::test]
    async fn owner_exit_is_detected_without_stopping_other_processes() {
        use std::os::windows::process::CommandExt;
        let mut child = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap();
        let owner = ConsoleOwner::open(child.id()).unwrap();
        assert!(!owner.exited().unwrap());
        let other = ConsoleOwner::open(std::process::id()).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        tokio::time::timeout(Duration::from_secs(2), owner.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(!other.exited().unwrap());
    }
}