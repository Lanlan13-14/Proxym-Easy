//! Remote rule-source configuration and durable last-known-good cache.

pub mod cache;
pub mod error;
pub mod fetch;
pub mod source;

pub use cache::{CacheMetadata, ReplacementState, RuleSourceCache};
pub use error::{RuleFormatKind, RuleSourceError, RuleSourceResult};
pub use source::{validate_http_url, ConfiguredFormat, RuleSourceConfig};
