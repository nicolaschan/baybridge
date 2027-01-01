use crate::{client::Event, crypto::Signed};

/// Return the highest-priority event still valid at the given Unix timestamp.
pub(crate) fn winning_event<'a>(
    events: impl IntoIterator<Item = &'a Signed<Event>>,
    now: u64,
) -> Option<&'a Event> {
    events
        .into_iter()
        .map(|signed| &signed.inner)
        .filter(|event| event.expires_at().is_none_or(|expiry| expiry > now))
        .max_by_key(|event| event.priority())
}
