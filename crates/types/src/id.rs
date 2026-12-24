use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::str::FromStr;

use crate::{Error, ErrorCode};

macro_rules! wide_id {
    ($($(#[$doc:meta])* $name:ident),*) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(
            /// The 16 bytes, shown as 32 hex digits.
            pub [u8; 16],
        );

        impl $name {
            /// Unique, not secret: it grants no authority.
            pub fn random() -> $name {
                let half = |n: u8| RandomState::new().hash_one(n);
                Self(((u128::from(half(0)) << 64) | u128::from(half(1))).to_le_bytes())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{:032x}", u128::from_be_bytes(self.0))
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(text: &str) -> Result<$name, Error> {
                if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(Error::new(
                        ErrorCode::InvalidArgument,
                        "an identity is 32 hex digits",
                    ));
                }
                let value = u128::from_str_radix(text, 16).expect("checked hex digits");
                Ok(Self(value.to_be_bytes()))
            }
        }
    )*};
}

macro_rules! number_id {
    ($($(#[$doc:meta])* $name:ident($int:ty)),*) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(
            /// The number.
            pub $int,
        );

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    )*};
}

wide_id!(
    /// The identity of a database, set by init.
    DatabaseId,
    /// The identity of a transaction, under which its outcome can be looked up.
    TransactionId,
    /// The identity of a pin that keeps a snapshot from being reclaimed.
    PinId,
    /// The identity of a preview of what a compaction would remove.
    PreviewId
);
number_id!(
    /// The number of commits that a state of the database has behind it.
    Revision(u64),
    /// The identity of a table, which a rename keeps.
    TableId(u32),
    /// The identity of a column, which a rename keeps.
    FieldId(u32),
    /// The identity of a key or CHECK.
    ConstraintId(u32),
    /// The identity of a row.
    RowId(u64)
);
