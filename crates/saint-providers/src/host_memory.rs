//! Host and process memory readings.
//!
//! Windows uses `GlobalMemoryStatusEx` (what Node's `os.totalmem()`/`os.freemem()` read) and
//! `GetProcessMemoryInfo` working-set size (what Node reports as `rss`). Linux reads
//! `/proc/<pid>/statm` and macOS asks `proc_pidinfo`. Host memory is `None` outside Windows, where
//! callers keep their own readers.

/// Total and used physical memory in bytes.
pub fn host_memory_bytes() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: MEMORYSTATUSEX is plain data; dwLength must be set before the call.
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut status) == 0 {
                return None;
            }
            let total = status.ullTotalPhys;
            Some((total, total.saturating_sub(status.ullAvailPhys)))
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Resident (working set) bytes of this process.
pub fn current_process_rss_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: the pseudo handle from GetCurrentProcess needs no closing.
        unsafe { working_set_bytes(GetCurrentProcess()) }
    }
    #[cfg(not(windows))]
    {
        process_rss_bytes(std::process::id())
    }
}

/// Resident (working set) bytes of another process, when it can be opened.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(windows)]
    {
        // SAFETY: `inspect` passes an open handle.
        inspect(pid, |handle| unsafe { working_set_bytes(handle) })
    }
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: only reads a system constant; pages are 16 or 64 KiB on some ARM hosts.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        pages.checked_mul(u64::try_from(page).ok()?)
    }
    #[cfg(target_os = "macos")]
    {
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: `info` is plain data and the call writes at most `size` bytes to it.
        unsafe {
            let mut info: libc::proc_taskinfo = std::mem::zeroed();
            let read = libc::proc_pidinfo(
                libc::c_int::try_from(pid).ok()?,
                libc::PROC_PIDTASKINFO,
                0,
                std::ptr::addr_of_mut!(info).cast(),
                size,
            );
            (read == size).then_some(info.pti_resident_size)
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Memory another process has committed, in or out of RAM, when it can be opened (Windows).
#[cfg(windows)]
pub fn process_committed_bytes(pid: u32) -> Option<u64> {
    // SAFETY: `inspect` passes an open handle.
    inspect(pid, |handle| unsafe { memory_counters(handle) })
        .map(|counters| counters.PagefileUsage as u64)
}

/// CPU time another process used since it started, when it can be opened (Windows).
#[cfg(windows)]
pub fn process_cpu_seconds(pid: u32) -> Option<f64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let seconds = |time: FILETIME| {
        let units = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        units as f64 / 1e7
    };
    // SAFETY: the handle is open and every pointer is to a live FILETIME.
    inspect(pid, |handle| unsafe {
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let [created, ended, kernel, user] = &mut times;
        let read = GetProcessTimes(handle, created, ended, kernel, user);
        (read != 0).then(|| seconds(times[2]) + seconds(times[3]))
    })
}

#[cfg(windows)]
fn inspect<T>(
    pid: u32,
    read: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> Option<T>,
) -> Option<T> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: the handle is checked for null and closed after use.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let found = read(handle);
        CloseHandle(handle);
        found
    }
}

#[cfg(windows)]
unsafe fn working_set_bytes(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    memory_counters(handle).map(|counters| counters.WorkingSetSize as u64)
}

#[cfg(windows)]
unsafe fn memory_counters(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Option<windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    counters.cb = size;
    if GetProcessMemoryInfo(handle, &mut counters, size) == 0 {
        return None;
    }
    Some(counters)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_uses_memory() {
        // More than a page count or a KiB count taken for bytes would give.
        assert!(current_process_rss_bytes().expect("own rss") > 1024 * 1024);
        assert!(process_rss_bytes(std::process::id()).expect("pid rss") > 1024 * 1024);
    }

    #[cfg(windows)]
    #[test]
    fn windows_memory_readings_are_nonzero() {
        let (total, used) = host_memory_bytes().expect("host memory");
        assert!(total > 0 && used > 0 && used <= total);
        assert!(process_committed_bytes(std::process::id()).expect("committed") > 0);
    }
}
