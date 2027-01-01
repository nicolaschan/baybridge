use itertools::Itertools;

use crate::{connectors::http::NamespaceResponse, crdt::winning_event, models::NamespaceValues};

pub(super) fn resolve_values<'a>(
    responses: impl Iterator<Item = &'a NamespaceResponse>,
    now: u64,
) -> Option<NamespaceValues> {
    let mut responses = responses.peekable();
    let namespace = responses.peek()?.namespace.clone();
    let mapping = responses
        .flat_map(|response| &response.events)
        .into_group_map_by(|event| event.verifying_key())
        .into_iter()
        .filter_map(|(key, events)| {
            let value = winning_event(events, now)?.value()?;
            Some((key, value))
        })
        .collect();
    Some(NamespaceValues { namespace, mapping })
}
