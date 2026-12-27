//! Can this machine run the model beside a browser?
//!
//! The reference machine is an 8 GB laptop. The OS, the browser (about 1 GB per busy tab group) and the agent need roughly 3 GB,
//! so the model's own minimum plus that must fit.

use crate::manifest::ModelEntry;

const GIB: u64 = 1024 * 1024 * 1024;
/// Memory kept for the OS, the browser and the agent.
pub const HEADROOM_GIB: u64 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RamVerdict {
    /// Fits with room for the browser.
    Ok,
    /// Fits the model but leaves less than the usual room: expect swapping with several tabs open.
    Tight { have_gb: f64, comfortable_gb: u64 },
    /// Less than the model's minimum.
    TooSmall { have_gb: f64, need_gb: u64 },
    /// The amount could not be read; not treated as a failure.
    Unknown,
}

/// Total memory in bytes, if the OS says.
pub fn total_ram_bytes() -> Option<u64> {
    let mut sys = sysinfo::System::new().ok()?;
    sys.refresh_memory();
    let t = sys.total_memory();
    (t > 0).then_some(t)
}

/// Pure so that it can be tested with any amount of memory.
pub fn assess(entry: &ModelEntry, total_bytes: Option<u64>) -> RamVerdict {
    let Some(total) = total_bytes else { return RamVerdict::Unknown };
    let have_gb = total as f64 / GIB as f64;
    // An "8 GB" laptop reports a little less than 8 GiB once the firmware has taken its share.
    if total < entry.min_ram_gb * GIB * 95 / 100 {
        RamVerdict::TooSmall { have_gb, need_gb: entry.min_ram_gb }
    } else if total < (entry.min_ram_gb + HEADROOM_GIB) * GIB * 95 / 100 {
        RamVerdict::Tight { have_gb, comfortable_gb: entry.min_ram_gb + HEADROOM_GIB }
    } else {
        RamVerdict::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Manifest;

    #[test]
    fn eight_gb_laptop_is_fine_and_smaller_machines_are_warned() {
        let e = Manifest::embedded().default_entry().unwrap().clone();
        assert_eq!(assess(&e, Some(8 * GIB)), RamVerdict::Ok);
        assert_eq!(assess(&e, Some(7_600_000_000)), RamVerdict::Ok, "what an 8 GB laptop reports");
        assert!(matches!(assess(&e, Some(5 * GIB)), RamVerdict::Tight { .. }));
        assert!(matches!(assess(&e, Some(2 * GIB)), RamVerdict::TooSmall { need_gb: 4, .. }));
        assert_eq!(assess(&e, None), RamVerdict::Unknown);
    }

    #[test]
    fn this_machine_reports_something() {
        // not asserting a value: only that reading it does not fail where it is supported
        if cfg!(any(target_os = "linux", target_os = "macos", target_os = "windows")) {
            assert!(total_ram_bytes().is_some());
        }
    }
}
