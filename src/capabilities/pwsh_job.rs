use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use tokio::process::Child;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::core::PCWSTR;

pub(super) struct ProcessTree {
    job: OwnedHandle,
}

impl ProcessTree {
    pub(super) fn contain(child: &Child) -> Option<ProcessTree> {
        let process = child.raw_handle()?;
        match ProcessTree::adopt(process) {
            Ok(tree) => Some(tree),
            Err(error) => {
                tracing::warn!(
                    "powershell runs outside a job object, so stopping it may leave its child processes running: {error}"
                );
                None
            }
        }
    }

    pub(super) fn release(self) {
        if let Err(error) = self.set_limits(JOB_OBJECT_LIMIT(0)) {
            tracing::warn!(
                "could not let processes started by powershell outlive the job: {error}"
            );
        }
    }

    fn adopt(process: RawHandle) -> std::io::Result<ProcessTree> {
        // SAFETY: no security attributes and no name are passed, so there are no pointers to keep alive.
        let job =
            unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(std::io::Error::other)?;
        // SAFETY: the handle was just created, is open, and nothing else owns or closes it.
        let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
        let tree = ProcessTree { job };
        tree.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        // SAFETY: the job handle is owned by tree and the process handle by the caller's Child, both open.
        unsafe { AssignProcessToJobObject(tree.handle(), HANDLE(process)) }
            .map_err(std::io::Error::other)?;
        Ok(tree)
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.job.as_raw_handle())
    }

    fn set_limits(&self, flags: JOB_OBJECT_LIMIT) -> std::io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = flags;
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .map_err(std::io::Error::other)?;
        // SAFETY: limits is a live JOBOBJECT_EXTENDED_LIMIT_INFORMATION and size is exactly its size.
        unsafe {
            SetInformationJobObject(
                self.handle(),
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size,
            )
        }
        .map_err(std::io::Error::other)
    }
}

#[cfg(test)]
pub(super) mod testing {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::time::Duration;

    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    pub(crate) fn watch(pid: u32) -> OwnedHandle {
        // SAFETY: OpenProcess takes plain values and returns a new handle or an error.
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .expect("the child process is still running when it is watched");
        // SAFETY: the handle was just opened, is valid, and nothing else owns or closes it.
        unsafe { OwnedHandle::from_raw_handle(process.0) }
    }

    pub(crate) async fn exits_within(process: OwnedHandle, limit: Duration) -> bool {
        let millis = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX);
        tokio::task::spawn_blocking(move || {
            // SAFETY: the closure owns process, so the handle stays open for the whole wait.
            let outcome = unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), millis) };
            outcome == WAIT_OBJECT_0
        })
        .await
        .expect("the wait for the child process finished")
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{exits_within, watch};
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;

    fn long_ping() -> Child {
        tokio::process::Command::new("ping.exe")
            .args(["-n", "120", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn closing_the_job_stops_its_processes() {
        let child = long_ping();
        let process = watch(child.id().unwrap());
        let tree = ProcessTree::contain(&child).unwrap();
        drop(tree);
        assert!(exits_within(process, Duration::from_secs(30)).await);
    }

    #[tokio::test]
    async fn released_processes_keep_running() {
        let mut child = long_ping();
        let process = watch(child.id().unwrap());
        ProcessTree::contain(&child).unwrap().release();
        assert!(!exits_within(process, Duration::from_secs(1)).await);
        child.kill().await.unwrap();
    }
}
