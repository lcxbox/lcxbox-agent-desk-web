use super::*;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{CREATE_SUSPENDED, ResumeThread};
use windows::core::HSTRING;

/// A job object. Every process the child creates joins it automatically, and
/// terminating the job terminates all of them.
///
/// `KILL_ON_JOB_CLOSE` is set as a backstop: if this process dies without
/// reclaiming, the kernel closes the last handle and tears the tree down
/// anyway. That covers the crash case no user-space cleanup can.
pub struct Platform {
    job: Option<HANDLE>,
}

// SAFETY: `job` is a handle to a job object, a process-wide kernel object with
// no thread affinity (unlike GDI or window handles). The Tokio runtime may
// move, poll, and drop this containment on any worker thread, so the handle
// must cross threads. The calls we make on it — `AssignProcessToJobObject`,
// `TerminateJobObject`, `CloseHandle` — are all thread-agnostic kernel calls,
// and ownership is only ever moved, never shared, so `Send` is sound and
// `Sync` is neither needed nor claimed.
unsafe impl Send for Platform {}

impl Platform {
    pub fn prepare(generation: &str) -> Result<(Self, Option<String>), ContainmentError> {
        // Named so a leaked job is identifiable in a diagnostic tool; the name
        // plays no part in reclamation.
        let name = format!("Local\\LcxboxExec-{generation}");
        let job = unsafe { CreateJobObjectW(None, &HSTRING::from(&name)) }.map_err(|e| {
            ContainmentError(
                desk_agent_protocol::native_diagnostic::NativeDiagnostic::new(
                    desk_agent_protocol::native_diagnostic::DiagnosticStage::ProcessContainment,
                    "CreateJobObjectW",
                    "hresult",
                    Some(i64::from(e.code().0)),
                    &e.message(),
                ),
            )
        })?;

        // A job of this name that already exists was not created for this
        // execution; a sandboxed process can create named objects in the
        // session, so never adopt one.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(ContainmentError::message(
                "a job object with this execution's name already exists",
            ));
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { core::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const core::ffi::c_void,
                core::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(|e| {
            unsafe {
                let _ = CloseHandle(job);
            }
            ContainmentError(
                desk_agent_protocol::native_diagnostic::NativeDiagnostic::new(
                    desk_agent_protocol::native_diagnostic::DiagnosticStage::ProcessContainment,
                    "SetInformationJobObject",
                    "hresult",
                    Some(i64::from(e.code().0)),
                    &e.message(),
                ),
            )
        })?;

        Ok((Self { job: Some(job) }, Some(name)))
    }

    pub fn apply(&self, _cmd: &mut Command) {
        // Nothing to set before the spawn: assignment needs a process handle.
    }

    pub fn adopt(&mut self, child: &Child) -> Result<(), ContainmentError> {
        let Some(job) = self.job else {
            return Err(ContainmentError::message("the job object is gone"));
        };
        let handle = child.raw_handle().ok_or_else(|| {
            ContainmentError::message("the child exited before it could be contained")
        })?;
        // Assignment happens just after the spawn rather than before it, because
        // a process handle is required. A grandchild created in that instant
        // would escape; since Windows 8 a process may belong to nested jobs, so
        // the child itself always joins even if something else already placed it
        // in a job.
        unsafe { AssignProcessToJobObject(job, HANDLE(handle)) }.map_err(|e| {
            ContainmentError(
                desk_agent_protocol::native_diagnostic::NativeDiagnostic::new(
                    desk_agent_protocol::native_diagnostic::DiagnosticStage::ProcessContainment,
                    "AssignProcessToJobObject",
                    "hresult",
                    Some(i64::from(e.code().0)),
                    &e.message(),
                ),
            )
        })?;
        Ok(())
    }

    pub fn job(&self) -> Option<HANDLE> {
        self.job
    }

    /// Start `cmd` as a member of the job from its first instruction.
    ///
    /// The process is created suspended, joins the job and only then runs,
    /// so nothing it starts can be created outside the job. (Creating it
    /// inside the job with `PROC_THREAD_ATTRIBUTE_JOB_LIST` needs the
    /// attribute-list spawn, which std does not offer on stable; the command
    /// keeps std's own argument quoting, environment and pipes this way.) A
    /// process that cannot join or resume is killed before it ran anything.
    pub fn spawn_in_job(
        &self,
        cmd: &mut std::process::Command,
    ) -> std::io::Result<std::process::Child> {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::{ChildExt, CommandExt};

        let job = self
            .job
            .ok_or_else(|| std::io::Error::other("the job object is gone"))?;
        cmd.creation_flags(CREATE_SUSPENDED.0);
        let mut child = cmd.spawn()?;
        let joined = unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())) }
            .map_err(|e| {
                std::io::Error::other(format!("AssignProcessToJobObject: {}", e.message()))
            })
            .and_then(|()| {
                let thread = HANDLE(child.main_thread_handle().as_raw_handle());
                if unsafe { ResumeThread(thread) } == u32::MAX {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        if let Err(error) = joined {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }

    pub fn identity_after_adopt(&self) -> Option<String> {
        // The job name was known before the spawn and has not changed.
        None
    }

    pub fn reclaim(
        &mut self,
    ) -> Result<(), desk_agent_protocol::native_diagnostic::NativeDiagnostic> {
        let Some(job) = self.job.take() else {
            return Ok(());
        };
        unsafe {
            // Terminate first: closing the handle alone relies on this being the
            // last reference, which the child having a handle can violate.
            let terminated = TerminateJobObject(job, 1);
            let closed = CloseHandle(job);
            terminated.and(closed).map_err(|error| {
                desk_agent_protocol::native_diagnostic::NativeDiagnostic::new(
                    desk_agent_protocol::native_diagnostic::DiagnosticStage::ProcessCleanup,
                    "TerminateJobObject/CloseHandle",
                    "hresult",
                    Some(i64::from(error.code().0)),
                    &error.message(),
                )
            })
        }
    }
}
