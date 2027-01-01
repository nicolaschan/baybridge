mod actions;
mod events;
mod namespace;

use std::time::{SystemTime, UNIX_EPOCH};

pub use crate::crypto::encode::encode_verifying_key;
pub use actions::{Actions, Expiry, Priority};
pub(crate) use events::{DeletionEvent, Event, RelevantEvents, SetEvent};

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
