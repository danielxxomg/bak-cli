//! Flat content-addressed store backed exclusively by [`SafeFs`].
//!
//! Layout beneath `store_root`:
//! - `blobs/sha256/<hex[0..2]>/<hex>.gz` — gzip-compressed raw file bytes
//! - `manifests/<snapshot_id>.json` — deterministic `format_version: 1` manifest
//! - `history.jsonl` — compact append-friendly index rewritten atomically
//! - `state/debounce.json` — per-path last snapshot timestamps (`CaseFoldKey` keys)
//! - `state/store.lock` — exclusive lock file used by garbage collection

use std::collections::HashSet;
use std::io::{Read, Write};

use bak_core::{
    BlobDigest, CanonicalRelPath, CoreError, EntryKind, EntryMeta, FsError, HashAlgorithm,
    LockGuard, ManifestEntry, SafeFs, SnapshotId, SnapshotManifest, SnapshotReason, VerifiedRoot,
    classify_path, is_rotating_auth,
};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CasError;

/// Current on-disk manifest schema version.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;

/// Default hard cap for decompressed blob reads (64 MiB).
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Store-relative path to the compact JSONL history index.
pub const HISTORY_REL_PATH: &str = "history.jsonl";

/// Store-relative path to the debounce timestamp state file.
pub const DEBOUNCE_REL_PATH: &str = "state/debounce.json";

/// Store-relative path to the exclusive store lock file.
pub const LOCK_REL_PATH: &str = "state/store.lock";

const BLOBS_SHARD_ROOT: &str = "blobs/sha256";
const MANIFESTS_DIR: &str = "manifests";
const STATE_DIR: &str = "state";
const PRIVATE_FILE_MODE: u32 = 0o600;
const DECOMPRESS_CHUNK_BYTES: usize = 8192;
// RFC 1952 minimum valid gzip stream: 10-byte header + 2-byte deflate block + 8-byte trailer.
const MIN_GZIP_BLOB_BYTES: u64 = 20;
const GZIP_DEFLATE_MAGIC: [u8; 3] = [0x1f, 0x8b, 0x08];

/// Result returned by [`FlatCasStore::put_blob`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PutBlobResult {
    /// Content SHA-256 digest of the raw uncompressed bytes.
    pub digest: BlobDigest,
    /// Size of the stored gzip-compressed blob in bytes.
    pub compressed_bytes: u64,
    /// `true` if a new blob was written (or a corrupt existing blob was replaced);
    /// `false` if a verified existing blob was deduplicated.
    pub was_new: bool,
}

/// Paginated manifest listing returned by [`FlatCasStore::list_manifests`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestPage {
    /// Manifests ordered newest-first.
    pub manifests: Vec<StoredManifest>,
    /// Deterministic cursor for the next page, or `None` when exhausted.
    pub next_cursor: Option<String>,
}

/// Summary metrics reported by [`FlatCasStore::gc_unreferenced`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcStats {
    /// Unix timestamp supplied to the garbage-collection run.
    pub gc_at_unix: i64,
    /// Number of newest manifests retained.
    pub manifests_kept: usize,
    /// Number of older manifests removed.
    pub manifests_pruned: usize,
    /// Number of referenced blobs kept on disk.
    pub blobs_kept: usize,
    /// Number of unreferenced blobs deleted from disk.
    pub blobs_deleted: usize,
    /// Total compressed bytes reclaimed from deleted blobs.
    pub bytes_reclaimed: u64,
}

/// Persisted entry kind tag inside `format_version: 1` manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredEntryKind {
    /// Regular file entry.
    Regular,
    /// Symbolic link entry (never dereferenced).
    Symlink,
}

/// Single entry inside a [`StoredManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredManifestEntry {
    /// Canonical relative path beneath the backed-up root.
    pub path: CanonicalRelPath,
    /// Entry kind (`regular` or `symlink`).
    pub kind: StoredEntryKind,
    /// Raw symlink target when `kind` is [`StoredEntryKind::Symlink`].
    pub symlink_target: Option<String>,
    /// Byte length (raw file size or symlink target length).
    pub size: u64,
    /// Last modification time in Unix seconds.
    pub mtime_unix: i64,
    /// POSIX permission mode bits (or synthesized equivalent on Windows).
    pub mode: u32,
    /// SHA-256 content digest for regular files.
    pub digest: Option<BlobDigest>,
}

impl StoredManifestEntry {
    /// Converts this entry into its `bak-core` [`EntryKind`].
    #[must_use]
    pub fn to_entry_kind(&self) -> EntryKind {
        match self.kind {
            StoredEntryKind::Regular => EntryKind::Regular,
            StoredEntryKind::Symlink => EntryKind::Symlink {
                target: self.symlink_target.clone().unwrap_or_default(),
            },
        }
    }

    /// Converts this entry into a domain [`ManifestEntry`], classifying sensitivity by path.
    #[must_use]
    pub fn to_domain(&self) -> ManifestEntry {
        let rotating_auth = is_rotating_auth(&self.path);
        let sensitivity = classify_path(&self.path, &[]);
        ManifestEntry {
            path: self.path.clone(),
            meta: EntryMeta {
                size: self.size,
                mode: self.mode,
                mtime_unix: self.mtime_unix,
                kind: self.to_entry_kind(),
                digest: self.digest,
            },
            sensitivity,
            rotating_auth,
        }
    }
}

/// Persisted snapshot manifest (`format_version: 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredManifest {
    /// Schema format version (always [`MANIFEST_FORMAT_VERSION`]).
    pub format_version: u32,
    /// Sortable snapshot identifier.
    pub snapshot_id: SnapshotId,
    /// Creation timestamp in Unix seconds.
    pub created_at_unix: i64,
    /// Trigger reason recorded for this snapshot.
    pub reason: SnapshotReason,
    /// Optional human-readable label.
    pub label: Option<String>,
    /// Whether any entry is classified as a credential or detected secret.
    pub contains_credentials: bool,
    /// Whether any entry holds rotating OAuth/session auth state.
    pub contains_rotating_auth: bool,
    /// Deterministic sorted list of snapshot entries.
    pub entries: Vec<StoredManifestEntry>,
}

impl StoredManifest {
    /// Serializes this manifest to canonical deterministic pretty-printed JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CasError::Json`] if serialization fails.
    pub fn to_canonical_json_bytes(&self) -> Result<Vec<u8>, CasError> {
        let wire = self.to_wire();
        let mut json = serde_json::to_string_pretty(&wire).map_err(|_| CasError::Json {
            context: "failed to serialize manifest".to_owned(),
        })?;
        json.push('\n');
        Ok(json.into_bytes())
    }

    /// Parses and validates a manifest from JSON bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CasError`] on invalid JSON, unsupported `format_version`, malformed paths,
    /// digests, or snapshot IDs.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, CasError> {
        let wire: ManifestWireOwned =
            serde_json::from_slice(bytes).map_err(|err| CasError::Json {
                context: format!(
                    "invalid manifest json at line {} column {}",
                    err.line(),
                    err.column()
                ),
            })?;
        wire.into_stored()
    }

    /// Converts this persisted manifest into the pure domain [`SnapshotManifest`].
    #[must_use]
    pub fn to_domain(&self) -> SnapshotManifest {
        let entries = self
            .entries
            .iter()
            .map(StoredManifestEntry::to_domain)
            .collect();
        SnapshotManifest::new(
            self.snapshot_id.clone(),
            self.created_at_unix,
            self.reason,
            entries,
        )
    }

    /// Serializes the manifest body (excluding `snapshot_id`) for deterministic ID derivation.
    ///
    /// # Errors
    ///
    /// Returns [`CasError::Json`] if serialization fails.
    pub(crate) fn canonical_id_seed_bytes(&self) -> Result<Vec<u8>, CasError> {
        let entries: Vec<EntryWire<'_>> = self.entries.iter().map(entry_to_wire).collect();
        let seed = ManifestSeedWire {
            format_version: self.format_version,
            created_at_unix: self.created_at_unix,
            reason: reason_to_str(self.reason),
            label: self.label.as_deref(),
            contains_credentials: self.contains_credentials,
            contains_rotating_auth: self.contains_rotating_auth,
            entries,
        };
        serde_json::to_vec(&seed).map_err(|_| CasError::Json {
            context: "failed to serialize manifest seed".to_owned(),
        })
    }

    fn to_wire(&self) -> ManifestWire<'_> {
        ManifestWire {
            format_version: self.format_version,
            snapshot_id: self.snapshot_id.as_str(),
            created_at_unix: self.created_at_unix,
            reason: reason_to_str(self.reason),
            label: self.label.as_deref(),
            contains_credentials: self.contains_credentials,
            contains_rotating_auth: self.contains_rotating_auth,
            entries: self.entries.iter().map(entry_to_wire).collect(),
        }
    }
}

/// Concrete flat SHA-256 + gzip content-addressed store.
///
/// All filesystem I/O passes through [`SafeFs`] scoped to a [`VerifiedRoot`].
#[derive(Debug, Clone)]
pub struct FlatCasStore {
    root: VerifiedRoot,
    max_blob_bytes: u64,
}

impl FlatCasStore {
    /// Creates a store rooted at `root` using [`DEFAULT_MAX_BLOB_BYTES`].
    #[must_use]
    pub const fn new(root: VerifiedRoot) -> Self {
        Self {
            root,
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
        }
    }

    /// Creates a store rooted at `root` with a custom decompressed blob byte limit.
    #[must_use]
    pub const fn with_max_blob_bytes(root: VerifiedRoot, max_blob_bytes: u64) -> Self {
        Self {
            root,
            max_blob_bytes,
        }
    }

    /// Returns the verified root directory of this store.
    #[must_use]
    pub const fn root(&self) -> &VerifiedRoot {
        &self.root
    }

    /// Returns the maximum decompressed blob size permitted on read.
    #[must_use]
    pub const fn max_blob_bytes(&self) -> u64 {
        self.max_blob_bytes
    }

    /// Hashes `raw` with SHA-256 and stores its gzip-compressed payload only if absent.
    ///
    /// # Errors
    ///
    /// Returns [`CasError`] if compression, directory creation, metadata inspection,
    /// or atomic writing fails.
    pub fn put_blob<F: SafeFs>(&self, fs: &F, raw: &[u8]) -> Result<PutBlobResult, CasError> {
        self.put_blob_inner(fs, raw, false, true)
    }

    /// Stores a blob atomically without per-blob `fsync`; callers must invoke
    /// [`SafeFs::sync_root`] (done by [`FlatCasStore::put_manifest`]) before committing.
    ///
    /// # Errors
    ///
    /// Returns [`CasError`] if compression, directory creation, metadata inspection,
    /// or atomic writing fails.
    pub fn put_blob_deferred<F: SafeFs>(
        &self,
        fs: &F,
        raw: &[u8],
    ) -> Result<PutBlobResult, CasError> {
        self.put_blob_inner(fs, raw, true, true)
    }

    /// Stores a blob whose digest is already referenced by a `sync_root`-committed manifest,
    /// avoiding full read/decompression while still replacing entries smaller than
    /// [`MIN_GZIP_BLOB_BYTES`] durably.
    pub(crate) fn put_blob_deferred_committed<F: SafeFs>(
        &self,
        fs: &F,
        raw: &[u8],
    ) -> Result<PutBlobResult, CasError> {
        self.put_blob_inner(fs, raw, true, false)
    }

    fn put_blob_inner<F: SafeFs>(
        &self,
        fs: &F,
        raw: &[u8],
        deferred: bool,
        verify_existing: bool,
    ) -> Result<PutBlobResult, CasError> {
        let digest = sha256_digest(raw);
        let rel = blob_rel_path(&digest)?;

        let repairing_existing = match fs.metadata(&self.root, &rel) {
            Ok(meta) => {
                let valid = if verify_existing {
                    self.existing_blob_matches(fs, &rel, meta.size, raw, &digest)?
                } else {
                    meta.size >= MIN_GZIP_BLOB_BYTES
                };
                if valid {
                    return Ok(PutBlobResult {
                        digest,
                        compressed_bytes: meta.size,
                        was_new: false,
                    });
                }
                true
            }
            Err(FsError::NotFound) => false,
            Err(err) => return Err(CasError::Fs(err)),
        };

        let compressed = compress_gzip(raw)?;
        let shard_dir = blob_shard_dir(&digest)?;
        fs.ensure_private_dir(&self.root, Some(&shard_dir))?;
        // Use durable write_atomic when repairing a torn/corrupt existing blob;
        // preserve deferred batched syncfs for normal new blob writes.
        if deferred && !repairing_existing {
            fs.write_atomic_deferred(&self.root, &rel, &compressed, PRIVATE_FILE_MODE)?;
        } else {
            fs.write_atomic(&self.root, &rel, &compressed, PRIVATE_FILE_MODE)?;
        }

        Ok(PutBlobResult {
            digest,
            compressed_bytes: compressed.len() as u64,
            was_new: true,
        })
    }

    fn existing_blob_matches<F: SafeFs>(
        &self,
        fs: &F,
        rel: &CanonicalRelPath,
        size: u64,
        expected_raw: &[u8],
        digest: &BlobDigest,
    ) -> Result<bool, CasError> {
        if size < MIN_GZIP_BLOB_BYTES {
            return Ok(false);
        }
        let existing = match fs.read_file(&self.root, rel) {
            Ok(bytes) => bytes,
            Err(FsError::NotFound) => return Ok(false),
            Err(err) => return Err(CasError::Fs(err)),
        };
        if (existing.len() as u64) < MIN_GZIP_BLOB_BYTES
            || !existing.starts_with(&GZIP_DEFLATE_MAGIC)
        {
            return Ok(false);
        }
        match decompress_gzip_capped(&existing, expected_raw.len() as u64, digest) {
            Ok(decoded) => Ok(decoded == expected_raw),
            Err(CasError::Decompression { .. } | CasError::BlobTooLarge { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Reads, safely decompresses (enforcing `max_blob_bytes`), and re-hashes a stored blob.
    ///
    /// # Errors
    ///
    /// Returns [`CasError::BlobTooLarge`] if decompression exceeds `max_blob_bytes`,
    /// [`CasError::IntegrityMismatch`] if re-hashing fails, or [`CasError::Fs`] /
    /// [`CasError::Decompression`] on I/O or gzip corruption.
    pub fn get_blob_verified<F: SafeFs>(
        &self,
        fs: &F,
        digest: &BlobDigest,
    ) -> Result<Vec<u8>, CasError> {
        let rel = blob_rel_path(digest)?;
        let compressed = fs.read_file(&self.root, &rel)?;
        let raw = decompress_gzip_capped(&compressed, self.max_blob_bytes, digest)?;
        let actual = sha256_digest(&raw);
        if actual != *digest {
            return Err(CasError::IntegrityMismatch {
                digest_prefix: digest.short_hex8(),
            });
        }
        Ok(raw)
    }

    /// Persists `manifest` atomically and updates `history.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`CasError`] if serialization, directory creation, or atomic writes fail.
    pub fn put_manifest<F: SafeFs>(
        &self,
        fs: &F,
        manifest: &StoredManifest,
    ) -> Result<(), CasError> {
        if manifest.format_version != MANIFEST_FORMAT_VERSION {
            return Err(CasError::UnsupportedManifestVersion {
                version: manifest.format_version,
            });
        }

        let bytes = manifest.to_canonical_json_bytes()?;
        let manifests_dir = rel_path(MANIFESTS_DIR)?;
        let manifest_rel = manifest_rel_path(&manifest.snapshot_id)?;
        fs.sync_root(&self.root)?;
        fs.ensure_private_dir(&self.root, Some(&manifests_dir))?;
        fs.write_atomic(&self.root, &manifest_rel, &bytes, PRIVATE_FILE_MODE)?;

        self.upsert_history_index(fs, manifest)?;
        Ok(())
    }

    /// Loads and validates a single snapshot manifest (strictly read-only).
    ///
    /// # Errors
    ///
    /// Returns [`CasError::SnapshotNotFound`] if missing, or another [`CasError`] on
    /// read failure, invalid JSON, unsupported version, or mismatched ID.
    pub fn get_manifest<F: SafeFs>(
        &self,
        fs: &F,
        snapshot_id: &SnapshotId,
    ) -> Result<StoredManifest, CasError> {
        let rel = manifest_rel_path(snapshot_id)?;
        let bytes = match fs.read_file(&self.root, &rel) {
            Ok(data) => data,
            Err(FsError::NotFound) => return Err(CasError::SnapshotNotFound),
            Err(err) => return Err(CasError::Fs(err)),
        };
        let manifest = StoredManifest::from_json_bytes(&bytes)?;
        if &manifest.snapshot_id != snapshot_id {
            return Err(CasError::ManifestFormat {
                context: "snapshot_id field does not match manifest filename".to_owned(),
            });
        }
        Ok(manifest)
    }

    /// Lists manifests newest-first with deterministic cursor pagination (strictly read-only).
    ///
    /// Resilient even when `history.jsonl` is missing or stale because the authoritative
    /// `manifests/` directory is enumerated directly.
    ///
    /// # Errors
    ///
    /// Returns [`CasError::InvalidCursor`] for malformed cursors or [`CasError`] if reading
    /// directory entries or manifests fails.
    pub fn list_manifests<F: SafeFs>(
        &self,
        fs: &F,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<ManifestPage, CasError> {
        let cursor_id = match cursor {
            Some(raw) => Some(SnapshotId::parse(raw).map_err(|_| CasError::InvalidCursor)?),
            None => None,
        };
        if limit == 0 {
            return Ok(ManifestPage {
                manifests: Vec::new(),
                next_cursor: None,
            });
        }

        let mut ids = self.list_manifest_ids(fs)?;
        let history_order = self.read_history_order(fs);
        ids.sort_by(|a, b| cmp_snapshot_ids_newest_first(a, b, &history_order));

        let filtered: Vec<SnapshotId> = match cursor_id.as_ref() {
            Some(c) => match ids.iter().position(|id| id == c) {
                Some(pos) => ids.into_iter().skip(pos + 1).collect(),
                None => ids
                    .into_iter()
                    .filter(|id| cmp_snapshot_ids_newest_first(id, c, &history_order).is_gt())
                    .collect(),
            },
            None => ids,
        };

        let has_more = filtered.len() > limit;
        let page_ids = filtered.into_iter().take(limit);
        let mut manifests = Vec::with_capacity(limit.min(64));
        for id in page_ids {
            manifests.push(self.get_manifest(fs, &id)?);
        }

        let next_cursor = if has_more {
            manifests.last().map(|m| m.snapshot_id.as_str().to_owned())
        } else {
            None
        };

        Ok(ManifestPage {
            manifests,
            next_cursor,
        })
    }

    /// Acquires the exclusive store lock, retains the newest `keep_last` manifests, and
    /// deletes only unreferenced SHA-256 blobs.
    ///
    /// Fails safely without deleting any manifest or blob if ANY manifest in `manifests/`
    /// is unreadable, has an invalid filename, or fails JSON/schema validation.
    ///
    /// # Errors
    ///
    /// Returns [`CasError::StoreLocked`] if locked, [`CasError::CorruptManifests`] if any
    /// manifest cannot be parsed, or [`CasError::Fs`] on I/O failure.
    pub fn gc_unreferenced<F: SafeFs>(
        &self,
        fs: &F,
        keep_last: usize,
        now_unix: i64,
    ) -> Result<GcStats, CasError> {
        let _lock = self.acquire_lock(fs)?;

        let (mut manifests, corrupt_count) = self.load_all_manifests_checked(fs)?;
        if corrupt_count > 0 {
            return Err(CasError::CorruptManifests {
                count: corrupt_count,
            });
        }

        let history_order = self.read_history_order(fs);
        manifests.sort_by(|a, b| {
            cmp_snapshot_ids_newest_first(&a.snapshot_id, &b.snapshot_id, &history_order)
        });
        let retain_len = keep_last.min(manifests.len());
        let (retained, pruned) = manifests.split_at(retain_len);

        let mut reachable: HashSet<BlobDigest> = HashSet::new();
        for manifest in retained {
            for entry in &manifest.entries {
                if let Some(digest) = entry.digest {
                    reachable.insert(digest);
                }
            }
        }

        let mut manifests_pruned = 0usize;
        for manifest in pruned {
            let rel = manifest_rel_path(&manifest.snapshot_id)?;
            fs.remove_file(&self.root, &rel)?;
            manifests_pruned += 1;
        }

        if manifests_pruned > 0 {
            self.rewrite_history_index(fs, retained)?;
        }

        let (blobs_kept, blobs_deleted, bytes_reclaimed) =
            self.sweep_unreferenced_blobs(fs, &reachable)?;

        Ok(GcStats {
            gc_at_unix: now_unix,
            manifests_kept: retained.len(),
            manifests_pruned,
            blobs_kept,
            blobs_deleted,
            bytes_reclaimed,
        })
    }

    /// Reads the persisted debounce timestamp map keyed by `CaseFoldKey` string.
    ///
    /// # Errors
    ///
    /// Returns [`CasError`] if reading or parsing `state/debounce.json` fails.
    pub fn read_debounce_state<F: SafeFs>(
        &self,
        fs: &F,
    ) -> Result<IndexMap<String, i64>, CasError> {
        let rel = rel_path(DEBOUNCE_REL_PATH)?;
        let bytes = match fs.read_file(&self.root, &rel) {
            Ok(data) => data,
            Err(FsError::NotFound) => return Ok(IndexMap::new()),
            Err(err) => return Err(CasError::Fs(err)),
        };
        serde_json::from_slice(&bytes).map_err(|err| CasError::Json {
            context: format!(
                "invalid debounce state at line {} column {}",
                err.line(),
                err.column()
            ),
        })
    }

    /// Atomically writes the debounce timestamp map in sorted key order.
    ///
    /// # Errors
    ///
    /// Returns [`CasError`] if serialization, directory creation, or writing fails.
    pub fn write_debounce_state<F: SafeFs>(
        &self,
        fs: &F,
        state: &IndexMap<String, i64>,
    ) -> Result<(), CasError> {
        let mut sorted_keys: Vec<(&String, i64)> = state.iter().map(|(k, &v)| (k, v)).collect();
        sorted_keys.sort_by_key(|(a, _)| *a);
        let mut canonical = IndexMap::with_capacity(sorted_keys.len());
        for (k, v) in sorted_keys {
            canonical.insert(k.as_str(), v);
        }

        let mut json = serde_json::to_string_pretty(&canonical).map_err(|_| CasError::Json {
            context: "failed to serialize debounce state".to_owned(),
        })?;
        json.push('\n');

        let state_dir = rel_path(STATE_DIR)?;
        let rel = rel_path(DEBOUNCE_REL_PATH)?;
        fs.ensure_private_dir(&self.root, Some(&state_dir))?;
        fs.write_atomic(&self.root, &rel, json.as_bytes(), PRIVATE_FILE_MODE)?;
        Ok(())
    }

    fn acquire_lock<F: SafeFs>(&self, fs: &F) -> Result<LockGuard, CasError> {
        let state_dir = rel_path(STATE_DIR)?;
        let lock_rel = rel_path(LOCK_REL_PATH)?;
        fs.ensure_private_dir(&self.root, Some(&state_dir))?;
        match fs.try_lock_exclusive(&self.root, &lock_rel) {
            Ok(guard) => Ok(guard),
            Err(FsError::WouldBlock) => Err(CasError::StoreLocked),
            Err(err) => Err(CasError::Fs(err)),
        }
    }

    fn list_manifest_ids<F: SafeFs>(&self, fs: &F) -> Result<Vec<SnapshotId>, CasError> {
        let manifests_dir = rel_path(MANIFESTS_DIR)?;
        let entries = match fs.list_dir(&self.root, Some(&manifests_dir)) {
            Ok(items) => items,
            Err(FsError::NotFound) => return Ok(Vec::new()),
            Err(err) => return Err(CasError::Fs(err)),
        };

        let mut ids = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.is_dir || entry.is_symlink {
                continue;
            }
            let Some(stem) = entry.name.strip_suffix(".json") else {
                continue;
            };
            let id = SnapshotId::parse(stem).map_err(|_| CasError::ManifestFormat {
                context: "manifest filename does not match snapshot id format".to_owned(),
            })?;
            ids.push(id);
        }
        Ok(ids)
    }

    fn load_all_manifests_checked<F: SafeFs>(
        &self,
        fs: &F,
    ) -> Result<(Vec<StoredManifest>, usize), CasError> {
        let manifests_dir = rel_path(MANIFESTS_DIR)?;
        let entries = match fs.list_dir(&self.root, Some(&manifests_dir)) {
            Ok(items) => items,
            Err(FsError::NotFound) => return Ok((Vec::new(), 0)),
            Err(err) => return Err(CasError::Fs(err)),
        };

        let mut manifests = Vec::with_capacity(entries.len());
        let mut corrupt_count = 0usize;

        for entry in entries {
            if entry.is_dir || entry.is_symlink {
                continue;
            }
            let Some(stem) = entry.name.strip_suffix(".json") else {
                corrupt_count += 1;
                continue;
            };
            let Ok(id) = SnapshotId::parse(stem) else {
                corrupt_count += 1;
                continue;
            };
            match self.get_manifest(fs, &id) {
                Ok(manifest) => manifests.push(manifest),
                Err(_) => corrupt_count += 1,
            }
        }

        Ok((manifests, corrupt_count))
    }

    fn sweep_unreferenced_blobs<F: SafeFs>(
        &self,
        fs: &F,
        reachable: &HashSet<BlobDigest>,
    ) -> Result<(usize, usize, u64), CasError> {
        let blobs_root = rel_path(BLOBS_SHARD_ROOT)?;
        let shards = match fs.list_dir(&self.root, Some(&blobs_root)) {
            Ok(items) => items,
            Err(FsError::NotFound) => return Ok((0, 0, 0)),
            Err(err) => return Err(CasError::Fs(err)),
        };

        let mut kept = 0usize;
        let mut deleted = 0usize;
        let mut bytes_reclaimed = 0u64;

        for shard in shards {
            if !shard.is_dir || shard.is_symlink {
                continue;
            }
            let shard_rel = CanonicalRelPath::parse(&format!("{BLOBS_SHARD_ROOT}/{}", shard.name))
                .map_err(CoreError::from)?;
            let blob_entries = fs.list_dir(&self.root, Some(&shard_rel))?;

            for entry in blob_entries {
                if entry.is_dir || entry.is_symlink {
                    continue;
                }
                let Some(hex) = entry.name.strip_suffix(".gz") else {
                    continue;
                };
                let Ok(digest) = BlobDigest::parse_hex(HashAlgorithm::Sha256, hex) else {
                    continue;
                };

                if reachable.contains(&digest) {
                    kept += 1;
                } else {
                    let blob_rel = CanonicalRelPath::parse(&format!(
                        "{BLOBS_SHARD_ROOT}/{}/{}",
                        shard.name, entry.name
                    ))
                    .map_err(CoreError::from)?;
                    fs.remove_file(&self.root, &blob_rel)?;
                    deleted += 1;
                    bytes_reclaimed = bytes_reclaimed.saturating_add(entry.size);
                }
            }
        }

        Ok((kept, deleted, bytes_reclaimed))
    }

    fn upsert_history_index<F: SafeFs>(
        &self,
        fs: &F,
        manifest: &StoredManifest,
    ) -> Result<(), CasError> {
        let history_rel = rel_path(HISTORY_REL_PATH)?;
        let new_line = serialize_history_line(manifest)?;
        let existing = match fs.read_file(&self.root, &history_rel) {
            Ok(bytes) => String::from_utf8(bytes).ok(),
            Err(FsError::NotFound) => Some(String::new()),
            Err(err) => return Err(CasError::Fs(err)),
        };

        let content = match existing {
            Some(prev) => {
                let id_str = manifest.snapshot_id.as_str();
                let mut lines: Vec<&str> = prev
                    .lines()
                    .filter(|line| {
                        let parsed = serde_json::from_str::<HistoryIdOnly<'_>>(line).ok();
                        parsed.is_some_and(|item| item.snapshot_id != id_str)
                    })
                    .collect();
                lines.push(&new_line);
                let mut out = lines.join("\n");
                out.push('\n');
                out
            }
            None => format!("{new_line}\n"),
        };

        fs.write_atomic(
            &self.root,
            &history_rel,
            content.as_bytes(),
            PRIVATE_FILE_MODE,
        )?;
        Ok(())
    }

    fn read_history_order<F: SafeFs>(&self, fs: &F) -> std::collections::HashMap<String, usize> {
        let mut order = std::collections::HashMap::new();
        let Ok(history_rel) = rel_path(HISTORY_REL_PATH) else {
            return order;
        };
        let Ok(bytes) = fs.read_file(&self.root, &history_rel) else {
            return order;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return order;
        };
        for (idx, line) in text.lines().enumerate() {
            if let Ok(item) = serde_json::from_str::<HistoryIdOnly<'_>>(line) {
                order.insert(item.snapshot_id.to_owned(), idx);
            }
        }
        order
    }

    fn rewrite_history_index<F: SafeFs>(
        &self,
        fs: &F,
        retained: &[StoredManifest],
    ) -> Result<(), CasError> {
        let history_rel = rel_path(HISTORY_REL_PATH)?;
        let mut out = String::new();
        for manifest in retained.iter().rev() {
            out.push_str(&serialize_history_line(manifest)?);
            out.push('\n');
        }
        fs.write_atomic(&self.root, &history_rel, out.as_bytes(), PRIVATE_FILE_MODE)?;
        Ok(())
    }
}

#[derive(Serialize)]
struct ManifestWire<'a> {
    format_version: u32,
    snapshot_id: &'a str,
    created_at_unix: i64,
    reason: &'a str,
    label: Option<&'a str>,
    contains_credentials: bool,
    contains_rotating_auth: bool,
    entries: Vec<EntryWire<'a>>,
}

#[derive(Serialize)]
struct ManifestSeedWire<'a> {
    format_version: u32,
    created_at_unix: i64,
    reason: &'a str,
    label: Option<&'a str>,
    contains_credentials: bool,
    contains_rotating_auth: bool,
    entries: Vec<EntryWire<'a>>,
}

#[derive(Serialize)]
struct EntryWire<'a> {
    path: &'a str,
    kind: StoredEntryKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    symlink_target: Option<&'a str>,
    size: u64,
    mtime_unix: i64,
    mode: u32,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct ManifestWireOwned {
    format_version: u32,
    snapshot_id: String,
    created_at_unix: i64,
    reason: String,
    label: Option<String>,
    contains_credentials: bool,
    contains_rotating_auth: bool,
    entries: Vec<EntryWireOwned>,
}

impl ManifestWireOwned {
    fn into_stored(self) -> Result<StoredManifest, CasError> {
        if self.format_version != MANIFEST_FORMAT_VERSION {
            return Err(CasError::UnsupportedManifestVersion {
                version: self.format_version,
            });
        }
        let snapshot_id = SnapshotId::parse(&self.snapshot_id).map_err(CoreError::from)?;
        let reason = parse_reason(&self.reason)?;

        let mut entries = Vec::with_capacity(self.entries.len());
        for raw in self.entries {
            let path = CanonicalRelPath::parse(&raw.path).map_err(CoreError::from)?;
            let digest = match raw.digest {
                Some(hex) => Some(
                    BlobDigest::parse_hex(HashAlgorithm::Sha256, &hex).map_err(CoreError::from)?,
                ),
                None => None,
            };
            if raw.kind == StoredEntryKind::Symlink && raw.symlink_target.is_none() {
                return Err(CasError::ManifestFormat {
                    context: "symlink entry is missing symlink_target".to_owned(),
                });
            }
            entries.push(StoredManifestEntry {
                path,
                kind: raw.kind,
                symlink_target: raw.symlink_target,
                size: raw.size,
                mtime_unix: raw.mtime_unix,
                mode: raw.mode,
                digest,
            });
        }

        Ok(StoredManifest {
            format_version: self.format_version,
            snapshot_id,
            created_at_unix: self.created_at_unix,
            reason,
            label: self.label,
            contains_credentials: self.contains_credentials,
            contains_rotating_auth: self.contains_rotating_auth,
            entries,
        })
    }
}

#[derive(Deserialize)]
struct EntryWireOwned {
    path: String,
    kind: StoredEntryKind,
    #[serde(default)]
    symlink_target: Option<String>,
    size: u64,
    mtime_unix: i64,
    mode: u32,
    digest: Option<String>,
}

#[derive(Serialize)]
struct HistoryEntryWire<'a> {
    snapshot_id: &'a str,
    created_at_unix: i64,
    reason: &'a str,
    label: Option<&'a str>,
    file_count: usize,
    contains_credentials: bool,
    contains_rotating_auth: bool,
}

#[derive(Deserialize)]
struct HistoryIdOnly<'a> {
    snapshot_id: &'a str,
}

fn entry_to_wire(entry: &StoredManifestEntry) -> EntryWire<'_> {
    EntryWire {
        path: entry.path.as_str(),
        kind: entry.kind,
        symlink_target: entry.symlink_target.as_deref(),
        size: entry.size,
        mtime_unix: entry.mtime_unix,
        mode: entry.mode,
        digest: entry.digest.map(|d| d.to_hex()),
    }
}

fn cmp_snapshot_ids_newest_first(
    a: &SnapshotId,
    b: &SnapshotId,
    history_order: &std::collections::HashMap<String, usize>,
) -> std::cmp::Ordering {
    // Format is `snap_YYYYMMDDTHHMMSSZ_<hash8>`; compare UTC second first,
    // then `history.jsonl` append position so same-second snapshots stay ordered.
    let a_str = a.as_str();
    let b_str = b.as_str();
    let a_ts = a_str.get(..21).unwrap_or(a_str);
    let b_ts = b_str.get(..21).unwrap_or(b_str);
    b_ts.cmp(a_ts)
        .then_with(|| history_order.get(b_str).cmp(&history_order.get(a_str)))
        .then_with(|| b.cmp(a))
}

fn serialize_history_line(manifest: &StoredManifest) -> Result<String, CasError> {
    let entry = HistoryEntryWire {
        snapshot_id: manifest.snapshot_id.as_str(),
        created_at_unix: manifest.created_at_unix,
        reason: reason_to_str(manifest.reason),
        label: manifest.label.as_deref(),
        file_count: manifest.entries.len(),
        contains_credentials: manifest.contains_credentials,
        contains_rotating_auth: manifest.contains_rotating_auth,
    };
    serde_json::to_string(&entry).map_err(|_| CasError::Json {
        context: "failed to serialize history entry".to_owned(),
    })
}

const fn reason_to_str(reason: SnapshotReason) -> &'static str {
    match reason {
        SnapshotReason::Manual => "manual",
        SnapshotReason::Scheduled => "scheduled",
        SnapshotReason::Hook => "hook",
        SnapshotReason::PreRestore => "pre-restore",
        SnapshotReason::PreExport => "pre-export",
    }
}

fn parse_reason(raw: &str) -> Result<SnapshotReason, CasError> {
    match raw {
        "manual" => Ok(SnapshotReason::Manual),
        "scheduled" => Ok(SnapshotReason::Scheduled),
        "hook" => Ok(SnapshotReason::Hook),
        "pre-restore" => Ok(SnapshotReason::PreRestore),
        "pre-export" => Ok(SnapshotReason::PreExport),
        _ => Err(CasError::ManifestFormat {
            context: "unknown snapshot reason".to_owned(),
        }),
    }
}

fn sha256_digest(bytes: &[u8]) -> BlobDigest {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let raw: [u8; 32] = hasher.finalize().into();
    BlobDigest::sha256(raw)
}

fn compress_gzip(raw: &[u8]) -> Result<Vec<u8>, CasError> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw).map_err(|_| CasError::Compression {
        context: "failed writing raw bytes to gzip encoder".to_owned(),
    })?;
    encoder.finish().map_err(|_| CasError::Compression {
        context: "failed finalizing gzip stream".to_owned(),
    })
}

fn decompress_gzip_capped(
    compressed: &[u8],
    max_bytes: u64,
    digest: &BlobDigest,
) -> Result<Vec<u8>, CasError> {
    let mut decoder = GzDecoder::new(compressed);
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut buf = [0u8; DECOMPRESS_CHUNK_BYTES];

    loop {
        let read_len = decoder
            .read(&mut buf)
            .map_err(|_| CasError::Decompression {
                context: format!("corrupt gzip stream for {}", digest.short_hex8()),
            })?;
        if read_len == 0 {
            break;
        }
        let next_total = total.checked_add(read_len as u64);
        if next_total.is_none_or(|sum| sum > max_bytes) {
            return Err(CasError::BlobTooLarge {
                digest_prefix: digest.short_hex8(),
                max_bytes,
            });
        }
        out.extend_from_slice(&buf[..read_len]);
        total = next_total.unwrap_or(max_bytes);
    }

    Ok(out)
}

fn blob_shard_dir(digest: &BlobDigest) -> Result<CanonicalRelPath, CasError> {
    let hex = digest.to_hex();
    rel_path(&format!("{BLOBS_SHARD_ROOT}/{}", &hex[..2]))
}

fn blob_rel_path(digest: &BlobDigest) -> Result<CanonicalRelPath, CasError> {
    let hex = digest.to_hex();
    rel_path(&format!("{BLOBS_SHARD_ROOT}/{}/{hex}.gz", &hex[..2]))
}

fn manifest_rel_path(snapshot_id: &SnapshotId) -> Result<CanonicalRelPath, CasError> {
    rel_path(&format!("{MANIFESTS_DIR}/{}.json", snapshot_id.as_str()))
}

fn rel_path(raw: &str) -> Result<CanonicalRelPath, CasError> {
    CanonicalRelPath::parse(raw)
        .map_err(CoreError::from)
        .map_err(CasError::from)
}
