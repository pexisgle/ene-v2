//! Whether a process runs under another, by walking Linux's parent links.

/// Whether `pid` runs under `ancestor`.
pub fn descendant(pid: u32, ancestor: u32) -> bool {
    let mut current = pid;
    for _ in 0..32 {
        let Some(parent) = parent_of(current) else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        if parent == 0 || parent == current {
            return false;
        }
        current = parent;
    }
    false
}

fn parent_of(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|line| line.starts_with("PPid:"))?;
    line["PPid:".len()..].trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This process runs under the one that started it, and not the other way
    /// round.
    #[test]
    fn a_process_runs_under_the_one_that_started_it() {
        let me = std::process::id();
        let parent = parent_of(me).expect("this process has a parent");
        assert!(descendant(me, parent));
        assert!(!descendant(parent, me));
    }
}
