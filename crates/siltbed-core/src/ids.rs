use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! define_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Generate a new time-ordered `UUIDv7` identifier.
            pub fn new() -> Self {
                Self(Uuid::now_v7().to_string())
            }

            /// Wrap an existing identifier string.
            pub fn from_raw(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

define_id!(ProjectId, "Opaque globally unique project identifier.");
define_id!(
    SessionId,
    "Globally unique conversation session identifier."
);
define_id!(
    EventId,
    "Globally unique normalized L1 message event identifier."
);
define_id!(
    MemoryId,
    "Globally unique logical L2 refined memory identifier."
);
define_id!(
    VersionId,
    "Globally unique immutable L2 memory version identifier (`UUIDv7`)."
);
define_id!(
    ReviewId,
    "Globally unique L2 review/audit action identifier."
);
