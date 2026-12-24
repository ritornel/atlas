#![forbid(unsafe_code)]

//! Frozen Static Metadata Atlas v1 wire format, cryptographic envelopes,
//! bounded zstd codec, binary duration index, and normalization rules.

pub mod caps;
pub mod codec;
pub mod dur_ds;
pub mod envelope;
pub mod error;
pub mod manifest;
pub mod normalize;
pub mod records;
pub mod registry;
pub mod sentinels;
pub mod shard;

pub use error::AtlasFormatError;
