use std::time::Duration;

use futures::{Stream, StreamExt, stream};
use itertools::Itertools;
use tokio_stream::wrappers::IntervalStream;

use super::unix_timestamp;
use crate::{
    connectors::{connection::Connection, http::NamespaceResponse},
    crdt::winning_event,
    models::NamespaceValues,
};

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

pub(super) fn updates<'a>(
    connections: &'a [Connection],
    name: &'a str,
    period: Duration,
) -> impl Stream<Item = NamespaceValues> + 'a {
    let polls = connections.iter().enumerate().map(|(index, connection)| {
        poll(connection, name, period).map(move |response| (index, response))
    });
    let mut state = NamespaceState::new(connections.len());
    stream::select_all(polls).filter_map(move |(index, response)| {
        futures::future::ready(state.update(index, response, unix_timestamp()))
    })
}

struct NamespaceState {
    snapshots: Vec<Option<NamespaceResponse>>,
    published: Option<NamespaceValues>,
}

impl NamespaceState {
    fn new(servers: usize) -> Self {
        Self {
            snapshots: (0..servers).map(|_| None).collect(),
            published: None,
        }
    }

    fn update(
        &mut self,
        index: usize,
        response: Option<NamespaceResponse>,
        now: u64,
    ) -> Option<NamespaceValues> {
        if let Some(response) = response {
            self.snapshots[index] = Some(response);
        }
        let snapshot = resolve_values(self.snapshots.iter().flatten(), now)?;
        if self.published.as_ref() == Some(&snapshot) {
            return None;
        }
        self.published = Some(snapshot.clone());
        Some(snapshot)
    }
}

fn poll<'a>(
    connection: &'a Connection,
    name: &'a str,
    period: Duration,
) -> impl Stream<Item = Option<NamespaceResponse>> + 'a {
    let mut timer = tokio::time::interval(period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    IntervalStream::new(timer)
        .map(move |_| connection.namespace(name))
        .buffered(1)
        .map(move |result| {
            result
                .inspect_err(|error| tracing::warn!("Failed to poll {}: {error}", connection.url()))
                .ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::{Actions, DeletionEvent, Event, SetEvent},
        configuration::{Configuration, HttpConnection},
        crypto::Signed,
    };
    use axum::{Json, Router, routing::get};
    use ed25519_dalek::{Signer, SigningKey};
    use tokio::{
        net::TcpListener,
        sync::{mpsc, oneshot},
        task::JoinSet,
        time::timeout,
    };

    fn key(writer: u8) -> SigningKey {
        SigningKey::from_bytes(&[writer; 32])
    }

    fn signed(writer: u8, event: Event) -> Signed<Event> {
        let key = key(writer);
        let bytes = bincode::encode_to_vec(&event, bincode::config::standard()).unwrap();
        Signed::new(event, key.verifying_key(), key.sign(&bytes))
    }

    fn entry(writer: u8, byte: u8, priority: u64, expires_at: Option<u64>) -> Signed<Event> {
        let event = Event::Set(SetEvent {
            name: "room".to_string().into(),
            priority,
            value: vec![byte].into(),
            expires_at,
        });
        signed(writer, event)
    }

    fn response(events: Vec<Signed<Event>>) -> Option<NamespaceResponse> {
        Some(NamespaceResponse {
            namespace: "room".into(),
            events,
        })
    }

    fn snapshot(entries: &[(u8, u8)]) -> Option<NamespaceValues> {
        Some(NamespaceValues {
            namespace: "room".into(),
            mapping: entries
                .iter()
                .map(|&(writer, byte)| (key(writer).verifying_key(), vec![byte].into()))
                .collect(),
        })
    }

    type Reply = oneshot::Sender<Vec<Signed<Event>>>;

    async fn server(tasks: &mut JoinSet<()>) -> (Connection, mpsc::UnboundedReceiver<Reply>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, requests) = mpsc::unbounded_channel();
        let route = get(move || async move {
            let (reply, events) = oneshot::channel();
            tx.send(reply).unwrap();
            Json(response(events.await.unwrap()))
        });
        let app = Router::new().route("/namespace/room", route);
        tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            Connection::Http(HttpConnection::new(url.parse().unwrap())),
            requests,
        )
    }

    #[tokio::test]
    async fn slow_server_does_not_block_namespace_updates() {
        let mut tasks = JoinSet::new();
        let (slow, mut slow_requests) = server(&mut tasks).await;
        let (fast, mut fast_requests) = server(&mut tasks).await;
        let actions = Actions::new(Configuration::new(Default::default(), vec![slow, fast]));
        let mut updates = actions.namespace_updates("room", Duration::from_millis(20));

        timeout(Duration::from_secs(3), async {
            let alice = entry(1, 10, 1, None);
            // Hold the first slow request open across two successful fast polls.
            let (first, held) = tokio::join!(updates.next(), async {
                let held = slow_requests.recv().await.unwrap();
                let reply = fast_requests.recv().await.unwrap();
                assert!(reply.send(vec![alice.clone()]).is_ok());
                held
            });
            assert_eq!(first, snapshot(&[(1, 10)]));

            let (second, ()) = tokio::join!(updates.next(), async {
                let reply = fast_requests.recv().await.unwrap();
                assert!(reply.send(vec![alice, entry(2, 20, 1, None)]).is_ok());
            });
            assert_eq!(second, snapshot(&[(1, 10), (2, 20)]));

            assert!(held.send(vec![entry(3, 30, 1, None)]).is_ok());
            assert_eq!(updates.next().await, snapshot(&[(1, 10), (2, 20), (3, 30)]));
        })
        .await
        .expect("namespace updates stalled");
    }

    #[test]
    fn failed_polls_preserve_the_snapshot_but_do_not_extend_expiry() {
        let mut state = NamespaceState::new(1);
        assert_eq!(state.update(0, None, 1), None);
        let events = vec![
            entry(1, 10, 1, None),
            entry(1, 20, 2, Some(100)),
            entry(2, 30, 1, Some(100)),
        ];
        assert_eq!(
            state.update(0, response(events), 2),
            snapshot(&[(1, 20), (2, 30)])
        );
        assert_eq!(state.update(0, None, 99), None);
        assert_eq!(state.update(0, None, 100), snapshot(&[(1, 10)]));
    }

    #[test]
    fn empty_snapshots_remove_keys_and_allow_identical_values_to_reappear() {
        let mut state = NamespaceState::new(1);
        assert_eq!(state.update(0, response(vec![]), 1), snapshot(&[]));
        let event = entry(1, 10, 1, None);
        assert_eq!(
            state.update(0, response(vec![event.clone()]), 2),
            snapshot(&[(1, 10)])
        );
        assert_eq!(
            state.update(0, response(vec![entry(1, 10, 2, None)]), 3),
            None
        );
        assert_eq!(state.update(0, response(vec![]), 4), snapshot(&[]));
        assert_eq!(
            state.update(0, response(vec![event]), 5),
            snapshot(&[(1, 10)])
        );
    }

    #[test]
    fn snapshots_follow_configuration_order_and_respect_deletions() {
        let mut state = NamespaceState::new(2);
        let later = response(vec![entry(1, 20, 1, None)]);
        let earlier = response(vec![entry(1, 10, 1, None), entry(2, 30, 1, None)]);
        assert_eq!(state.update(1, later, 1), snapshot(&[(1, 20)]));
        assert_eq!(state.update(0, earlier, 2), snapshot(&[(1, 20), (2, 30)]));
        let delete = Event::Delete(DeletionEvent {
            name: "room".to_string().into(),
            priority: 2,
        });
        let deleted = response(vec![signed(1, delete)]);
        assert_eq!(state.update(1, deleted, 3), snapshot(&[(2, 30)]));
        assert_eq!(
            state.update(1, response(vec![]), 4),
            snapshot(&[(1, 10), (2, 30)])
        );
    }
}
