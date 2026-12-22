use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::str::FromStr;

use crate::{Error, ErrorCode};

macro_rules! wide_id {
    ($($name:ident),*) => {$(
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub [u8; 16]);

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
    ($($name:ident($int:ty)),*) => {$(
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub $int);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    )*};
}

wide_id!(DatabaseId, TransactionId);
number_id!(
    Revision(u64),
    TableId(u32),
    FieldId(u32),
    ConstraintId(u32),
    RowId(u64)
);
