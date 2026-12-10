//! Strongly typed identifiers and BLAKE3 digest value object.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Errors returned when parsing typed identifiers or BLAKE3 digests.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("invalid UUID: {0}")]
    InvalidUuid(String),
    #[error("invalid BLAKE3 hash (expected 64 lowercase hex characters): {0}")]
    InvalidBlake3Hash(String),
}

macro_rules! define_uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            /// Generates a new time-ordered UUIDv7 identifier.
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing [`Uuid`].
            #[must_use]
            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// Returns the inner [`Uuid`].
            #[must_use]
            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s)
                    .map(Self)
                    .map_err(|_| IdError::InvalidUuid(s.to_owned()))
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl From<$name> for Uuid {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

define_uuid_id!(
    /// Unique identifier for a [`crate::Project`].
    ProjectId
);
define_uuid_id!(
    /// Unique identifier for an [`crate::Iteration`].
    IterationId
);
define_uuid_id!(
    /// Unique identifier for a [`crate::Decision`] in the Decision Ledger.
    DecisionId
);
define_uuid_id!(
    /// Unique identifier for a conversational [`crate::Thread`].
    ThreadId
);
define_uuid_id!(
    /// Unique identifier for a chat/tool [`crate::Message`].
    MessageId
);
define_uuid_id!(
    /// Unique identifier for an [`crate::Artifact`] record.
    ArtifactId
);
define_uuid_id!(
    /// Unique identifier for a [`crate::Verification`] record.
    VerificationId
);

/// Validated 64-character lowercase hexadecimal BLAKE3 content digest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Blake3Hash(String);

impl Blake3Hash {
    /// Expected hex character length of a 256-bit BLAKE3 digest.
    pub const HEX_LEN: usize = 64;

    /// Validates and constructs a [`Blake3Hash`] from a 64-char hex string.
    /// Uppercase hex characters are normalized to lowercase.
    pub fn parse(input: impl AsRef<str>) -> Result<Self, IdError> {
        let raw = input.as_ref();
        if raw.len() != Self::HEX_LEN || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(IdError::InvalidBlake3Hash(raw.to_owned()));
        }
        Ok(Self(raw.to_ascii_lowercase()))
    }

    /// Encodes a raw 32-byte BLAKE3 digest into lowercase hexadecimal.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(Self::HEX_LEN);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        Self(out)
    }

    /// Returns the 64-character lowercase hex slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// First two hex characters for level-1 CAS directory sharding.
    #[must_use]
    pub fn shard_l1(&self) -> &str {
        &self.0[0..2]
    }

    /// Characters 2..4 for level-2 CAS directory sharding.
    #[must_use]
    pub fn shard_l2(&self) -> &str {
        &self.0[2..4]
    }
}

impl fmt::Display for Blake3Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Blake3Hash {
    type Err = IdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Blake3Hash {
    type Error = IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl TryFrom<&str> for Blake3Hash {
    type Error = IdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<Blake3Hash> for String {
    fn from(value: Blake3Hash) -> Self {
        value.0
    }
}

impl AsRef<str> for Blake3Hash {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Serialize for Blake3Hash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Blake3Hash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(s).map_err(serde::de::Error::custom)
    }
}
