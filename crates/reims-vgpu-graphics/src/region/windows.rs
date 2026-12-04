//! The region's own memory on Windows: committed private memory (`VirtualAlloc`). Its pages are
//! zeros, and each takes a physical page only as it is first touched, as Linux's and macOS's
//! anonymous mappings do; Windows charges the whole length to the system's commit limit at once.

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
#[cfg(test)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, SEC_COMMIT, UnmapViewOfFile,
};

/// A pagefile-backed section (`CreateFileMappingW`) kept open alongside the region's view so
/// the host VMM can duplicate and share BAR 2 directly with the hypervisor.
pub(super) struct Section(OwnedHandle);

impl Section {
    /// Returns the raw Win32 `HANDLE` for this section.
    pub(super) fn raw(&self) -> *mut c_void {
        self.0.as_raw_handle()
    }
}

/// Maps `len` zero-initialized bytes backed by an anonymous pagefile section (`CreateFileMappingW`
/// + `MapViewOfFile`) with `FILE_MAP_WRITE` access; returns `None` if the host refuses it.
pub(super) fn map_section(len: usize) -> Option<(*mut u8, Section)> {
    let bytes = u64::try_from(len).ok()?;
    let high = u32::try_from(bytes >> 32).ok()?;
    let low = u32::try_from(bytes & 0xffff_ffff).ok()?;
    // SAFETY: creates an unnamed pagefile-backed section with default security attributes.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | SEC_COMMIT,
            high,
            low,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        return None;
    }
    // SAFETY: `handle` is a newly created section handle owned solely here.
    let section = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: maps the full section writable at an address picked by Windows.
    let view = unsafe { MapViewOfFile(section.as_raw_handle(), FILE_MAP_WRITE, 0, 0, len) };
    if view.Value.is_null() {
        return None;
    }
    Some((view.Value.cast(), Section(section)))
}

/// Unmaps a view created by [`map_section`] and closes its section handle afterwards.
///
/// # Safety
///
/// `base` must be the pointer returned by [`map_section`], with nothing accessing it afterwards.
pub(super) unsafe fn unmap_section(base: *mut u8, section: Section) {
    // SAFETY: `base` came from `MapViewOfFile` and no references to the view remain.
    unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: base.cast() }) };
    drop(section);
}

/// `len` bytes of committed private memory, zeros, each page made resident as it is first
/// touched; `None` where the host refuses it.
#[cfg(test)]
pub(super) fn map(len: usize) -> Option<*mut u8> {
    // SAFETY: a fresh allocation, at an address the system picks.
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            len,
            MEM_RESERVE | MEM_COMMIT,
            PAGE_READWRITE,
        )
    };
    (!base.is_null()).then_some(base.cast())
}

/// Frees what [`map`] made.
///
/// # Safety
///
/// `base` is an allocation [`map`] made, which nothing reaches after this.
#[cfg(test)]
pub(super) unsafe fn unmap(base: *mut u8, _len: usize) {
    // SAFETY: the caller's allocation, released whole (a release takes a length of 0).
    unsafe { VirtualFree(base.cast(), 0, MEM_RELEASE) };
}

/// The process's peak working set in bytes.
#[cfg(test)]
pub(super) fn peak_resident() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the counters are plain data the call fills, given their size.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap();
    counters.cb = size;
    assert_ne!(
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) },
        0
    );
    u64::try_from(counters.PeakWorkingSetSize).unwrap()
}
