// SPDX-License-Identifier: MPL-2.0
//! Only the system installer layout is trusted. Per-user builds and
//! sandboxes without a verifiable Hub identity stay unavailable.

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe extern "C" {
    fn getppid() -> i32;
    fn geteuid() -> u32;
}

#[cfg(target_os = "linux")]
pub fn authenticated() -> bool {
    use std::{fs, os::unix::fs::MetadataExt, path::Path};
    const HUB: &str = "/opt/maktab/maktab-desktop-hub/bin/maktab-desktop-hub";
    // SAFETY: getppid and geteuid have no preconditions.
    let (pid, uid) = unsafe { (getppid(), geteuid()) };
    let parent = format!("/proc/{pid}");
    if pid <= 1
        || !fs::metadata(&parent).is_ok_and(|m| m.uid() == uid)
        || !fs::read_link(format!("{parent}/exe")).is_ok_and(|path| path == Path::new(HUB))
        || !fs::metadata(HUB).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
    {
        return false;
    }
    // SAFETY: getppid has no preconditions. Reject reparenting.
    unsafe { getppid() == pid }
}

#[cfg(target_os = "macos")]
pub fn authenticated() -> bool {
    use std::ffi::c_void;
    const PROC_PIDTBSDINFO: i32 = 3;
    // XNU sys/proc_info.h, struct proc_bsdinfo. Only the effective UID
    // is read. Preserve the alignment and size of both trailing time fields.
    #[repr(C)]
    struct ProcBsdInfo {
        _flags_status_xstatus_pid_ppid: [u32; 5],
        uid: u32,
        _gid_ruid_rgid_svuid_svgid_reserved: [u32; 6],
        _comm: [u8; 16],
        _name: [u8; 32],
        _nfiles_pgid_pjobc_tdev_tpgid: [u32; 5],
        _nice: i32,
        _start: [u64; 2],
    }
    const _: () = assert!(size_of::<ProcBsdInfo>() == 136);
    const _: () = assert!(std::mem::offset_of!(ProcBsdInfo, uid) == 20);
    unsafe extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut c_void, size: u32) -> i32;
    }
    use std::{fs, mem::MaybeUninit, os::unix::fs::MetadataExt};
    const HUB: &str = "/Applications/maktab-desktop-hub.app/Contents/MacOS/maktab-desktop-hub";
    let mut path = [0u8; 4096];
    let mut info = MaybeUninit::<ProcBsdInfo>::uninit();
    let size = size_of::<ProcBsdInfo>() as i32;
    // SAFETY: both buffers have exactly the advertised capacity. Inspect
    // BSD info only on a complete read, and check the parent again.
    unsafe {
        let pid = getppid();
        pid > 1
            && proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) == size
            && info.assume_init().uid == geteuid()
            && proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) > 0
            && std::ffi::CStr::from_bytes_until_nul(&path)
                .is_ok_and(|p| p.to_bytes() == HUB.as_bytes())
            && fs::metadata(HUB).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
            && getppid() == pid
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        ffi::c_void,
        os::windows::io::{AsRawHandle, RawHandle},
    };

    const TH32CS_SNAPPROCESS: u32 = 2;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 8;
    const TOKEN_USER: i32 = 1;

    // tlhelp32.h: th32DefaultHeapID is pointer-sized. Its alignment also
    // changes the padding before the field and at the end of the struct.
    #[repr(C)]
    struct ProcessEntry32W {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }
    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<ProcessEntry32W>() == 568);
        assert!(std::mem::offset_of!(ProcessEntry32W, parent) == 32);
    };
    #[cfg(target_pointer_width = "32")]
    const _: () = {
        assert!(size_of::<ProcessEntry32W>() == 556);
        assert!(std::mem::offset_of!(ProcessEntry32W, parent) == 24);
    };

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }
    const _: () = assert!(size_of::<TokenUser>() == 2 * size_of::<usize>());

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
        fn Process32FirstW(snapshot: RawHandle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: RawHandle, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: RawHandle) -> i32;
        fn GetNamedPipeServerProcessId(pipe: RawHandle, pid: *mut u32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
        fn QueryFullProcessImageNameW(
            process: RawHandle,
            flags: u32,
            path: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn GetCurrentProcess() -> RawHandle;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
        fn GetTokenInformation(
            token: RawHandle,
            class: i32,
            buffer: *mut c_void,
            size: u32,
            written: *mut u32,
        ) -> i32;
        fn EqualSid(a: *mut c_void, b: *mut c_void) -> i32;
    }

    struct Handle(RawHandle);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: only successful snapshot, process and token opens
            // transfer ownership. Neither pipes nor pseudo-handles are owned.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn parent_id() -> Option<u32> {
        // SAFETY: ProcessEntry32W consists solely of integers. The OS receives
        // its exact size, and the snapshot stays open through enumeration.
        unsafe {
            let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if raw as isize == -1 {
                return None;
            }
            let snapshot = Handle(raw);
            let mut item: ProcessEntry32W = std::mem::zeroed();
            item.size = size_of::<ProcessEntry32W>() as u32;
            let mut ok = Process32FirstW(snapshot.0, &mut item);
            while ok != 0 {
                if item.pid == std::process::id() {
                    return Some(item.parent);
                }
                ok = Process32NextW(snapshot.0, &mut item);
            }
            None
        }
    }

    fn user(process: RawHandle, buffer: &mut [usize; 64]) -> Option<*mut c_void> {
        // SAFETY: read only a complete TOKEN_USER from pointer-aligned storage.
        // The SID points into the caller's buffer, which outlives EqualSid.
        unsafe {
            let mut raw = std::ptr::null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut raw) == 0 {
                return None;
            }
            let token = Handle(raw);
            let mut size = 0;
            if GetTokenInformation(
                token.0,
                TOKEN_USER,
                buffer.as_mut_ptr().cast(),
                size_of_val(buffer) as u32,
                &mut size,
            ) == 0
                || size < size_of::<TokenUser>() as u32
            {
                return None;
            }
            let sid = (*buffer.as_ptr().cast::<TokenUser>()).user.sid;
            (!sid.is_null()).then_some(sid)
        }
    }

    pub(super) fn verify() -> Option<bool> {
        const HUB: &str = r"C:\Program Files\Maktab\maktab-desktop-hub\maktab-desktop-hub.exe";
        let pid = parent_id()?;
        let mut path = [0u16; 512];
        let mut len = path.len() as u32;
        let mut ours = [0; 64];
        let mut theirs = [0; 64];
        // SAFETY: use live owned handles and bounded buffers, and keep both
        // TOKEN_USER allocations in scope through the EqualSid comparison.
        unsafe {
            for pipe in [
                std::io::stdin().as_raw_handle(),
                std::io::stdout().as_raw_handle(),
            ] {
                let mut server = 0;
                if GetNamedPipeServerProcessId(pipe, &mut server) == 0 || server != pid {
                    return None;
                }
            }
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if raw.is_null() {
                return None;
            }
            let parent = Handle(raw);
            if QueryFullProcessImageNameW(parent.0, 0, path.as_mut_ptr(), &mut len) == 0
                || !String::from_utf16(&path[..len as usize])
                    .ok()?
                    .eq_ignore_ascii_case(HUB)
            {
                return None;
            }
            Some(
                EqualSid(
                    user(GetCurrentProcess(), &mut ours)?,
                    user(parent.0, &mut theirs)?,
                ) != 0,
            )
        }
    }
}

#[cfg(windows)]
pub fn authenticated() -> bool {
    windows::verify() == Some(true)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn authenticated() -> bool {
    false
}
