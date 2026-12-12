//! Linux with glibc: give the memory of large buffers back to the OS.
//!
//! A screenshot of a 130x70 screen needs a 5.9 MB image buffer plus the encoded
//! PNG and its base64 text. glibc serves the first such block with `mmap` and
//! unmaps it when freed, but freeing it also raises the dynamic mmap and trim
//! thresholds. Later blocks then come from the arenas and can stay resident
//! after they are freed, in each tokio worker thread's arena that served one.
//!
//! Setting `M_MMAP_THRESHOLD` switches that adjustment off, so every block of
//! at least that size is unmapped when freed. Measured 2026-12-12 (glibc 2.39,
//! WSL2, 24 CPUs), private memory after 20 `screenshot` calls at 130x70: 23-26
//! MB without it, 6.9 MB with it. Most of the rest is the output buffers that
//! rmcp and tokio keep for the next reply.
//!
//! Every large allocation then page-faults its memory in again, which adds
//! about 4-5 ms to a screenshot of that size (24 ms without it). Calling
//! `malloc_trim(0)` after each screenshot instead adds only about 2 ms but
//! frees less: private memory was still 12-21 MB after the same 20 calls.

use nix::libc;

/// Same as glibc's default. Setting it explicitly is what matters: glibc then
/// stops raising it at run time.
const MMAP_THRESHOLD_BYTES: libc::c_int = 128 * 1024;

/// Pin the mmap threshold at `MMAP_THRESHOLD_BYTES` for the whole process.
/// Returns `false` if glibc rejected the value.
pub fn fix_mmap_threshold() -> bool {
    // SAFETY: `mallopt` takes two integers and only changes malloc's settings.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, MMAP_THRESHOLD_BYTES) == 1 }
}

#[cfg(test)]
mod tests {
    use super::fix_mmap_threshold;

    #[test]
    fn glibc_accepts_the_threshold() {
        assert!(fix_mmap_threshold());
    }
}
