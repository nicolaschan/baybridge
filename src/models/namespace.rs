use std::collections::HashMap;

use ed25519_dalek::VerifyingKey;

use super::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceValues {
    pub namespace: String,
    pub mapping: HashMap<VerifyingKey, Value>,
}
