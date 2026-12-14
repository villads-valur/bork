//! Wall-clock time as bork stores it.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch, the unit of every timestamp bork persists
/// (`done_at`, `deleted_at`, backup and update-check times). 0 if the clock
/// is set before 1970.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Milliseconds since the Unix epoch, for comparing with timestamps that
/// other tools report in milliseconds (Rex). Never persisted.
pub fn unix_now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_in_seconds_not_millis() {
        // 2020-01-01 and 2100-01-01, in seconds.
        let now = unix_now();
        assert!((1_577_836_800..4_102_444_800).contains(&now), "{now}");
    }
}
