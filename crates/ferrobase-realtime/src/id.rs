//! Realtime client identifiers.
//!
//! PocketBase creates client ids with `security.RandomString(40)`: 40
//! characters from the `[A-Za-z0-9]` alphabet, drawn from `crypto/rand`.
//! Ferrobase uses the OS random source directly ([`getrandom`]) with rejection
//! sampling so every character is uniformly distributed, exactly like Go's
//! `crypto/rand.Int`.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Length of a generated PocketBase realtime client id.
pub const CLIENT_ID_LENGTH: usize = 40;

/// Alphabet used for generated ids (`A-Z`, `a-z`, `0-9`).
pub const CLIENT_ID_ALPHABET: &[u8; 62] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Error returned when the OS random source is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("failed to read from the operating system random source: {message}")]
pub struct RandomIdError {
    /// Human readable cause.
    pub message: String,
}

/// A realtime client id.
///
/// The id is also used as the SSE `id:` field and as the OAuth2 `state`
/// parameter, so generated values stay URL-safe (`[A-Za-z0-9]{40}`).
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientId(String);

impl ClientId {
    /// Generates a new random 40-character id.
    ///
    /// # Panics
    ///
    /// Panics when the OS random source fails, mirroring Go's
    /// `security.RandomString` which panics on `crypto/rand` errors. Use
    /// [`ClientId::try_generate`] to handle the failure.
    pub fn generate() -> Self {
        Self::try_generate().expect("operating system random source is unavailable")
    }

    /// Generates a new random 40-character id, returning an error instead of
    /// panicking when the OS random source fails.
    pub fn try_generate() -> Result<Self, RandomIdError> {
        Self::try_generate_with_len(CLIENT_ID_LENGTH)
    }

    /// Generates a random id with a custom length (testing/embedding helper).
    pub fn try_generate_with_len(length: usize) -> Result<Self, RandomIdError> {
        let mut out = String::with_capacity(length);
        let mut buffer = [0_u8; 256];
        let alphabet_len = CLIENT_ID_ALPHABET.len() as u8;
        // Largest multiple of the alphabet length that fits in a byte; bytes at
        // or above it are rejected to keep the distribution uniform.
        let cutoff = 256 - (256 % alphabet_len as usize);

        while out.len() < length {
            getrandom::fill(&mut buffer).map_err(|error| RandomIdError {
                message: error.to_string(),
            })?;

            for byte in buffer {
                if out.len() == length {
                    break;
                }
                if usize::from(byte) < cutoff {
                    out.push(char::from(
                        CLIENT_ID_ALPHABET[usize::from(byte) % usize::from(alphabet_len)],
                    ));
                }
            }
        }

        Ok(Self(out))
    }

    /// Wraps an existing string as a client id.
    ///
    /// No charset validation is performed: hooks and tests may register custom
    /// clients with arbitrary ids, like PocketBase's public `Client` interface
    /// allows.
    pub fn from_string(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the number of bytes in the id.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` for a zero-length id (never produced by
    /// [`ClientId::generate`]).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Consumes the id and returns the inner string.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl fmt::Debug for ClientId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ClientId({:?})", self.0)
    }
}

impl AsRef<str> for ClientId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for ClientId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl From<&str> for ClientId {
    fn from(id: &str) -> Self {
        Self(id.to_owned())
    }
}

impl From<ClientId> for String {
    fn from(id: ClientId) -> Self {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn generated_id_has_go_length_and_alphabet() {
        let id = ClientId::generate();

        assert_eq!(id.len(), CLIENT_ID_LENGTH);
        assert!(
            id.as_str()
                .bytes()
                .all(|byte| CLIENT_ID_ALPHABET.contains(&byte)),
            "unexpected characters in {}",
            id
        );
    }

    #[test]
    fn generated_ids_are_unique() {
        let ids: HashSet<String> = (0..1_000)
            .map(|_| ClientId::generate().into_string())
            .collect();

        assert_eq!(ids.len(), 1_000);
    }

    #[test]
    fn custom_length_and_serde_are_supported() {
        let id = ClientId::try_generate_with_len(7).expect("generate id");
        assert_eq!(id.len(), 7);

        let encoded = serde_json::to_string(&id).expect("serialize id");
        assert_eq!(encoded, format!("\"{}\"", id));

        let decoded: ClientId = serde_json::from_str(&encoded).expect("deserialize id");
        assert_eq!(decoded, id);
    }

    #[test]
    fn wraps_existing_strings_without_validation() {
        let id = ClientId::from_string("custom id");

        assert_eq!(id.as_str(), "custom id");
        assert_eq!(id.to_string(), "custom id");
        assert_eq!(format!("{id:?}"), "ClientId(\"custom id\")");
        assert!(!id.is_empty());
    }
}
