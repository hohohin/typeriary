use std::time::{SystemTime, UNIX_EPOCH};

pub mod compile;
pub mod daemon;
pub mod store;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
