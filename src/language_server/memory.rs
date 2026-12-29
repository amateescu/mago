//! Keeps the resident memory of a long-running server close to what it uses. The settings of the allocator suit a
//! command that ends after one run.

#[cfg(all(target_os = "linux", target_env = "gnu", not(feature = "dhat-heap")))]
unsafe extern "C" {
    fn mi_collect(force: bool);
}

/// Turns off transparent huge pages, because a huge page stays resident while any part of it is in use.
/// The extension hosts inherit this.
pub(super) fn disable_huge_pages() {
    #[cfg(target_os = "linux")]
    // SAFETY: This option only takes integers. When it fails, the process keeps its huge pages.
    unsafe {
        libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }
}

/// Returns the memory that the load of a workspace freed to the system. Each thread has its own pages.
pub(super) fn release_unused() {
    #[cfg(all(target_os = "linux", target_env = "gnu", not(feature = "dhat-heap")))]
    {
        // SAFETY: A thread may collect its own heap at any time.
        rayon::broadcast(|_| unsafe { mi_collect(true) });
        // SAFETY: As above, for the thread that loads the workspace.
        unsafe { mi_collect(true) };
    }
}
