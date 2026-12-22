//! Whether a process runs under another. Only Linux can tell, through its
//! parent links; elsewhere only the processes a caller started are known.

/// Whether `pid` runs under `ancestor`. Other systems cannot tell, so nothing
/// is known to be a descendant of anything.
pub fn descendant(_pid: u32, _ancestor: u32) -> bool {
    false
}
