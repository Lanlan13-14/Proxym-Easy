use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::rule_sources::error::{RuleFormatKind, RuleSourceError, RuleSourceResult};
use crate::rule_sources::source::RuleSourceConfig;

/// Durable description of the body currently published for one rule source.
///
/// The metadata file is replaced in the same directory as the body, after the
/// body file is already in place. Readers that see new metadata therefore also
/// see the body it names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMetadata {
    pub name: String,
    pub url: String,
    pub format: RuleFormatKind,
    /// Byte length of the published body.
    pub size_bytes: u64,
    /// FNV-1a 64 of the published body. Used to skip a no-op replacement.
    pub content_hash: u64,
    /// Unix seconds when the body was accepted. Not a clock used for decoding.
    pub updated_unix: u64,
    /// Monotonic publication counter. A replacement always increments it.
    pub generation: u64,
}

/// Explicit states of one publication. Invalid combinations are not representable:
/// `Failed` keeps the previous generation, and `Replacing` is only the in-memory
/// phase between writing the temporary body and publishing metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplacementState {
    /// No body has been published.
    Empty,
    /// `metadata` describes the body at `body_path`.
    Published { metadata: CacheMetadata },
    /// A candidate body is on disk under a temporary name and is not visible yet.
    Replacing {
        previous: Option<CacheMetadata>,
        candidate_hash: u64,
        candidate_size: u64,
    },
    /// The last attempt did not publish. `previous` is unchanged.
    Failed {
        previous: Option<CacheMetadata>,
        reason: String,
    },
}

/// Owns the two stable paths for one source and drives [`ReplacementState`].
#[derive(Clone, Debug)]
pub struct RuleSourceCache {
    body_path: PathBuf,
    meta_path: PathBuf,
    state: ReplacementState,
}

impl RuleSourceCache {
    pub fn paths(config: &RuleSourceConfig) -> RuleSourceResult<(PathBuf, PathBuf)> {
        config.validate()?;
        let dir = PathBuf::from(&config.cache_dir);
        Ok((
            dir.join(format!("{}.bin", config.name)),
            dir.join(format!("{}.meta", config.name)),
        ))
    }

    /// Load published metadata if both files exist. A missing pair is `Empty`.
    /// A body without metadata, or metadata that does not describe that body,
    /// is `Failed` and does not pretend to be published.
    pub fn open(config: &RuleSourceConfig) -> RuleSourceResult<Self> {
        let (body_path, meta_path) = Self::paths(config)?;
        let state = if meta_path.is_file() {
            match load_metadata(&meta_path) {
                Ok(metadata) => match fs::read(&body_path) {
                    Ok(body)
                        if body.len() as u64 == metadata.size_bytes
                            && fnv1a64(&body) == metadata.content_hash
                            && metadata.name == config.name =>
                    {
                        ReplacementState::Published { metadata }
                    }
                    Ok(_) => ReplacementState::Failed {
                        previous: None,
                        reason: "cached body does not match metadata".into(),
                    },
                    Err(error) => ReplacementState::Failed {
                        previous: None,
                        reason: format!("cannot read cached body: {error}"),
                    },
                },
                Err(error) => ReplacementState::Failed {
                    previous: None,
                    reason: error.to_string(),
                },
            }
        } else if body_path.is_file() {
            ReplacementState::Failed {
                previous: None,
                reason: "cached body has no metadata".into(),
            }
        } else {
            ReplacementState::Empty
        };
        Ok(Self {
            body_path,
            meta_path,
            state,
        })
    }

    pub fn state(&self) -> &ReplacementState {
        &self.state
    }

    /// Return the active or last-known-good publication. A failed update must
    /// not make the previous generation unavailable to readers.
    pub fn published(&self) -> Option<&CacheMetadata> {
        match &self.state {
            ReplacementState::Published { metadata } => Some(metadata),
            ReplacementState::Replacing { previous, .. }
            | ReplacementState::Failed { previous, .. } => previous.as_ref(),
            ReplacementState::Empty => None,
        }
    }

    /// Whether a scheduled refresh is due. An interval of zero is manual-only;
    /// callers can still invoke `update_from_bytes` explicitly.
    pub fn update_due(&self, config: &RuleSourceConfig, now_unix: u64) -> RuleSourceResult<bool> {
        config.validate()?;
        if config.interval_seconds == 0 {
            return Ok(false);
        }
        match self.published() {
            None => Ok(true),
            Some(metadata)
                if metadata.url != config.url
                    || config
                        .format
                        .is_some_and(|format| format.kind() != metadata.format) =>
            {
                Ok(true)
            }
            Some(metadata) => {
                Ok(now_unix.saturating_sub(metadata.updated_unix) >= config.interval_seconds)
            }
        }
    }

    /// Accept a body supplied by the caller (for example, an HTTP client),
    /// identify its container prefix, and publish it through the bounded cache.
    /// This method performs no network request and does not replace full format
    /// decoding/validation by the caller.
    pub fn update_from_bytes(
        &mut self,
        config: &RuleSourceConfig,
        body: &[u8],
        now_unix: u64,
    ) -> RuleSourceResult<bool> {
        let format = detect_format(body)?;
        self.replace(config, format, body, now_unix)
    }

    /// Publish `body` as the new generation.
    ///
    /// Same hash and format as the current publication is a no-op and returns
    /// `false`. Otherwise the body is written to a sibling temporary file,
    /// renamed onto the stable body path, and only then is metadata written
    /// and renamed. A failure before the metadata rename leaves the previous
    /// publication readable.
    pub fn replace(
        &mut self,
        config: &RuleSourceConfig,
        format: RuleFormatKind,
        body: &[u8],
        now_unix: u64,
    ) -> RuleSourceResult<bool> {
        config.validate()?;
        if config
            .format
            .is_some_and(|expected| expected.kind() != format)
        {
            return Err(RuleSourceError::MismatchedFormat {
                expected: config.format.expect("checked").kind(),
                found: format,
            });
        }
        if body.len() as u64 > config.size_limit_bytes {
            let reason = format!(
                "body is {} bytes, limit is {}",
                body.len(),
                config.size_limit_bytes
            );
            self.fail(reason.clone());
            return Err(RuleSourceError::Cache(reason));
        }
        let content_hash = fnv1a64(body);
        let previous = self.published().cloned();
        if let Some(current) = &previous {
            if current.content_hash == content_hash
                && current.format == format
                && current.size_bytes == body.len() as u64
            {
                return Ok(false);
            }
        }
        self.state = ReplacementState::Replacing {
            previous: previous.clone(),
            candidate_hash: content_hash,
            candidate_size: body.len() as u64,
        };
        let parent = self
            .body_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Err(error) = fs::create_dir_all(parent) {
            let reason = format!("cannot create cache directory: {error}");
            self.fail(reason.clone());
            return Err(RuleSourceError::Cache(reason));
        }
        let generation = previous.as_ref().map(|item| item.generation).unwrap_or(0) + 1;
        let temp_body = parent.join(format!(".{}.{generation}.body.tmp", config.name));
        let temp_meta = parent.join(format!(".{}.{generation}.meta.tmp", config.name));
        if let Err(error) = write_new(&temp_body, body) {
            let _ = fs::remove_file(&temp_body);
            let reason = format!("cannot write temporary body: {error}");
            self.fail(reason.clone());
            return Err(RuleSourceError::Cache(reason));
        }
        if let Err(error) = fs::rename(&temp_body, &self.body_path) {
            let _ = fs::remove_file(&temp_body);
            let reason = format!("cannot publish body: {error}");
            self.fail(reason.clone());
            return Err(RuleSourceError::Cache(reason));
        }
        let metadata = CacheMetadata {
            name: config.name.clone(),
            url: config.url.clone(),
            format,
            size_bytes: body.len() as u64,
            content_hash,
            updated_unix: now_unix,
            generation,
        };
        let encoded = match serde_yaml::to_string(&metadata) {
            Ok(encoded) => encoded,
            Err(error) => {
                let reason = format!("cannot encode metadata: {error}");
                self.fail(reason.clone());
                return Err(RuleSourceError::Cache(reason));
            }
        };
        if let Err(error) = write_new(&temp_meta, encoded.as_bytes()) {
            let _ = fs::remove_file(&temp_meta);
            let reason = format!("cannot write temporary metadata: {error}");
            self.fail(reason.clone());
            return Err(RuleSourceError::Cache(reason));
        }
        if let Err(error) = fs::rename(&temp_meta, &self.meta_path) {
            let _ = fs::remove_file(&temp_meta);
            let reason = format!("cannot publish metadata: {error}");
            self.fail(reason.clone());
            return Err(RuleSourceError::Cache(reason));
        }
        self.state = ReplacementState::Published { metadata };
        Ok(true)
    }

    fn fail(&mut self, reason: String) {
        let previous = match &self.state {
            ReplacementState::Published { metadata } => Some(metadata.clone()),
            ReplacementState::Replacing { previous, .. }
            | ReplacementState::Failed { previous, .. } => previous.clone(),
            ReplacementState::Empty => None,
        };
        self.state = ReplacementState::Failed { previous, reason };
    }
}

fn load_metadata(path: &Path) -> RuleSourceResult<CacheMetadata> {
    let text = fs::read_to_string(path)
        .map_err(|error| RuleSourceError::Cache(format!("cannot read metadata: {error}")))?;
    serde_yaml::from_str(&text)
        .map_err(|error| RuleSourceError::Cache(format!("cannot parse metadata: {error}")))
}

fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Public so tests can assert the hash stored in metadata without reimplementing it.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Current unix seconds, used only as cache metadata. Decoding never reads the clock.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Read a published body. Returns `None` when nothing is published.
pub fn read_published(cache: &RuleSourceCache) -> RuleSourceResult<Option<Vec<u8>>> {
    let Some(metadata) = cache.published() else {
        return Ok(None);
    };
    let mut file = File::open(&cache.body_path)
        .map_err(|error| RuleSourceError::Cache(format!("cannot open published body: {error}")))?;
    let mut body = Vec::new();
    file.read_to_end(&mut body)
        .map_err(|error| RuleSourceError::Cache(format!("cannot read published body: {error}")))?;
    if body.len() as u64 != metadata.size_bytes || fnv1a64(&body) != metadata.content_hash {
        return Err(RuleSourceError::Cache(
            "published body changed after metadata was read".into(),
        ));
    }
    Ok(Some(body))
}

impl RuleSourceCache {
    pub fn body_path(&self) -> &Path {
        &self.body_path
    }

    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }
}
