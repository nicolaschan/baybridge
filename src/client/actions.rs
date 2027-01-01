use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{
    configuration::Configuration,
    crdt::winning_event,
    crypto::{
        CryptoKey, Signed,
        encode::{decode_verifying_key, encode_verifying_key},
    },
    models::{ContentBlock, Name, NamespaceValues, Value},
};
use anyhow::Result;
use bon::bon;
use ed25519_dalek::VerifyingKey;
use futures::{Stream, future::join_all};

use super::{DeletionEvent, Event, SetEvent, namespace, unix_timestamp};

pub struct Actions {
    config: Configuration,
}

#[derive(Clone, Copy, Debug)]
pub enum Priority {
    Now,
    Explicit(u64),
}

pub enum Expiry {
    ExpiresAt(u64),
    Ttl(Duration),
}

#[bon]
impl Actions {
    pub fn new(config: Configuration) -> Actions {
        Actions { config }
    }

    async fn prepare_signed_event(
        &self,
        name: Name,
        value: Value,
        expiry: Option<Expiry>,
        priority: Priority,
    ) -> Result<Signed<Event>> {
        let mut crypto_key = CryptoKey::from_config(&self.config).await;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let expires_at = expiry.map(|expiry| match expiry {
            Expiry::ExpiresAt(timestamp) => timestamp,
            Expiry::Ttl(ttl) => now + ttl.as_secs(),
        });
        Ok(crypto_key.sign(Event::Set(SetEvent {
            name,
            value,
            priority: match priority {
                Priority::Now => now,
                Priority::Explicit(value) => value,
            },
            expires_at,
        })))
    }

    /// Attempt every server once. A single accepted write is sufficient.
    #[builder]
    pub async fn set(
        &self,
        name: Name,
        value: Value,
        expiry: Option<Expiry>,
        priority: Priority,
    ) -> Result<()> {
        let event = self
            .prepare_signed_event(name, value, expiry, priority)
            .await?;
        let connections = self.config.get_connections();
        anyhow::ensure!(!connections.is_empty(), "No Baybridge servers configured");
        let writes = connections
            .iter()
            .map(|connection| connection.set(event.clone()));
        let results = join_all(writes).await;
        if results.iter().any(Result::is_ok) {
            return Ok(());
        }
        let failures = connections
            .iter()
            .zip(results)
            .filter_map(|(connection, result)| {
                result
                    .err()
                    .map(|error| format!("{}: {error:#}", connection.url()))
            })
            .collect::<Vec<_>>();
        anyhow::bail!("All Baybridge writes failed: {}", failures.join("; "))
    }

    pub async fn delete(&self, name: Name) -> Result<()> {
        let mut crypto_key = CryptoKey::from_config(&self.config).await;

        let event = Event::Delete(DeletionEvent { name, priority: 0 });
        let signed = crypto_key.sign(event);

        let set_futures = self
            .config
            .get_connections()
            .iter()
            .map(|conn| conn.set(signed.clone()));
        join_all(set_futures).await;
        Ok(())
    }

    pub async fn get(&self, verifying_key_string: &str, name: &Name) -> Result<Value> {
        let verifying_key = decode_verifying_key(verifying_key_string)?;
        let relevant_events_futures = self
            .config
            .get_connections()
            .iter()
            .map(|conn| conn.get(&verifying_key, name))
            .collect::<Vec<_>>();
        let responses = join_all(relevant_events_futures).await;
        let combined_events = responses.iter().flatten().flat_map(|events| &events.events);
        // TODO: verify events
        winning_event(combined_events, unix_timestamp())
            .and_then(Event::value)
            .ok_or_else(|| anyhow::anyhow!("Value not found"))
    }

    pub async fn get_by_key(&self, verifying_key: &VerifyingKey, name: &Name) -> Result<Value> {
        self.get(&encode_verifying_key(verifying_key), name).await
    }

    pub async fn get_mine(&self, name: &Name) -> Result<Value> {
        let verifying_key = self.whoami().await;
        self.get_by_key(&verifying_key, name).await
    }

    pub async fn namespace(&self, name: &str) -> Result<NamespaceValues> {
        let namespace_futures = self
            .config
            .get_connections()
            .iter()
            .map(|conn| conn.namespace(name));
        let responses = join_all(namespace_futures).await;
        namespace::resolve_values(responses.iter().flatten(), unix_timestamp())
            .ok_or_else(|| anyhow::anyhow!("Namespace not found"))
    }

    /// Emit the first successful snapshot, then a complete snapshot whenever
    /// the resolved values change. Servers are polled independently.
    /// Dropping the stream cancels pending reads.
    pub fn namespace_updates<'a>(
        &'a self,
        name: &'a str,
        period: Duration,
    ) -> impl Stream<Item = NamespaceValues> + 'a {
        namespace::updates(self.config.get_connections(), name, period)
    }

    pub async fn whoami(&self) -> VerifyingKey {
        let crypto_key = CryptoKey::from_config(&self.config).await;
        crypto_key.verifying()
    }

    pub async fn get_immutable(&self, hash: &blake3::Hash) -> Result<ContentBlock> {
        let content_futures = self
            .config
            .get_connections()
            .iter()
            .map(|conn| conn.get_immutable(hash));
        join_all(content_futures)
            .await
            .into_iter()
            .filter_map(Result::ok)
            .next()
            .ok_or_else(|| anyhow::anyhow!("Immutable content not found"))
    }

    pub async fn set_immutable(&self, data: ContentBlock) -> Result<blake3::Hash> {
        let set_futures = self
            .config
            .get_connections()
            .iter()
            .map(|conn| conn.set_immutable(data.clone()));
        join_all(set_futures)
            .await
            .into_iter()
            .filter_map(Result::ok)
            .next()
            .ok_or_else(|| anyhow::anyhow!("Failed to set immutable content"))
    }
}
