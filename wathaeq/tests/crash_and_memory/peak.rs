// SPDX-License-Identifier: MPL-2.0
//! OS high-water marks in bytes. The child can finish between two polls,
//! so collect its lifetime peak when reaping it rather than sampling RSS.
use std::io;
use std::mem::MaybeUninit;
use std::process::{Child, ExitStatus};

#[cfg(target_os = "linux")]
pub fn current() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .expect("missing VmHWM");
    let kib = line.trim().strip_suffix("kB").unwrap().trim();
    kib.parse::<u64>().unwrap() * 1024
}

#[cfg(target_os = "macos")]
pub fn current() -> u64 {
    let mut usage = MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: the output is writable and only read on success.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(rc, 0, "getrusage: {}", io::Error::last_os_error());
    // SAFETY: getrusage initialized the output. Darwin reports bytes.
    unsafe { usage.assume_init() }.ru_maxrss.try_into().unwrap()
}

#[cfg(unix)]
pub fn try_wait(child: &mut Child) -> io::Result<Option<(ExitStatus, u64)>> {
    use std::os::unix::process::ExitStatusExt;

    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let mut status = 0;
    let mut usage = MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: wait for this child only, with writable status and usage.
    // This is the sole reaper. Calling Child::try_wait first loses the rusage.
    let rc = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, usage.as_mut_ptr()) };
    if rc < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    if rc != pid {
        return Ok(None);
    }
    // SAFETY: a matching PID means wait4 filled in both outputs.
    let peak = u64::try_from(unsafe { usage.assume_init() }.ru_maxrss).unwrap();
    #[cfg(target_os = "linux")]
    let peak = peak * 1024; // Linux reports KiB, Darwin reports bytes.
    Ok(Some((ExitStatus::from_raw(status), peak)))
}

#[cfg(windows)]
fn working_set(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };

    let mut counters = MaybeUninit::<PROCESS_MEMORY_COUNTERS>::uninit();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: callers keep the process handle alive for this query.
    // The supplied buffer and its length describe exactly one counter set.
    if unsafe { GetProcessMemoryInfo(handle, counters.as_mut_ptr(), size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the query succeeded and initialized the counters.
    Ok(unsafe { counters.assume_init() }.PeakWorkingSetSize as u64)
}

#[cfg(windows)]
pub fn current() -> u64 {
    // SAFETY: this pseudo-handle is always valid for the current process.
    working_set(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() }).unwrap()
}

#[cfg(windows)]
pub fn try_wait(child: &mut Child) -> io::Result<Option<(ExitStatus, u64)>> {
    use std::os::windows::io::AsRawHandle;

    let Some(status) = child.try_wait()? else {
        return Ok(None);
    };
    // The Child still owns the handle, even after the process has exited.
    Ok(Some((status, working_set(child.as_raw_handle())?)))
}
