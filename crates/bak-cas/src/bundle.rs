//! Bounded canonical framed bundle codec (`BAKBUNDLE\x02`) and type-state
//! import/export workflows.
//!
//! Frame layout (encrypted inside `age` on disk so zero plaintext temp files are
//! ever written when sealing credentials):
//! 1. 10-byte magic: `BAKBUNDLE\x02`
//! 2. 4-byte little-endian header byte length (`1..=MAX_BUNDLE_HEADER_BYTES`)
//! 3. Canonical JSON header (`format_version: 1`, snapshot metadata, entries sorted by
//!    [`bak_core::CaseFoldKey`])
//! 4. Exact raw payloads of each regular entry in header order (verified via SHA-256)

use std::any::Any;
use std::collections::HashSet;
use std::fmt;
use std::io::{self, Cursor, Read, Write};

use bak_core::{
    BlobDigest, BundleCipher, CanonicalRelPath, CleanScanProof, CoreError, DecryptionSpec,
    EntryKind, ExportPlan, HashAlgorithm, ImportBundle, ImportError, ImportLimits, Planned,
    RawImportEntry, RestorePlan, SafeFs, Sealed, SecretsExcluded, SkippedExportEntry, SnapshotId,
    Unsealed, VerifiedImportEntry, VerifiedRoot, is_rotating_auth,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::cipher::AgeCipher;
use crate::error::CasError;
use crate::ops::sha256_bytes;
use crate::store::{FlatCasStore, StoredEntryKind};

/// 10-byte magic prefix identifying the pure-Rust framed bundle format.
pub const BUNDLE_MAGIC: &[u8; 10] = b"BAKBUNDLE\x02";

/// Current framed bundle header schema version.
pub const BUNDLE_FORMAT_VERSION: u32 = 1;

/// Default maximum total plaintext bundle size (256 MiB).
pub const DEFAULT_MAX_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;

/// Hard upper bound on serialized JSON bundle header bytes (16 MiB).
pub const MAX_BUNDLE_HEADER_BYTES: usize = 16 * 1024 * 1024;

const PRIVATE_FILE_MODE: u32 = 0o600;
const CHUNK_BYTES: usize = 8192;

/// Summary metadata returned by [`export_encrypted_bundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedBundleMeta {
    /// Source snapshot identifier stored in the bundle header.
    pub snapshot_id: SnapshotId,
    /// Creation timestamp in Unix seconds.
    pub created_at_unix: i64,
    /// Number of entries archived in the bundle.
    pub entry_count: usize,
    /// Total uncompressed plaintext payload bytes (excluding framing/header).
    pub total_plaintext_bytes: u64,
    /// Final encrypted ciphertext bytes written atomically with mode `0600`.
    pub ciphertext_bytes: u64,
    /// SHA-256 digest of the final encrypted ciphertext bytes.
    pub ciphertext_sha256: [u8; 32],
    /// Whether any Tier-1 credential or detected-secret entry is included.
    pub contains_credentials: bool,
    /// Whether any entry holds rotating OAuth/session auth state.
    pub contains_rotating_auth: bool,
    /// Metadata of entries omitted by policy (never secret bytes).
    pub skipped_credentials: Vec<SkippedExportEntry>,
}

/// Verified entry and optional zeroized payload decoded from an encrypted bundle.
pub struct StagedImportEntry {
    /// Validated entry metadata and sensitivity classification.
    pub entry: VerifiedImportEntry,
    /// Exact verified raw bytes for regular files (`None` for symlinks).
    pub payload: Option<Zeroizing<Vec<u8>>>,
}

impl fmt::Debug for StagedImportEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StagedImportEntry")
            .field("entry", &self.entry)
            .field(
                "payload",
                &self.payload.as_ref().map(|_| bak_core::mask_secret()),
            )
            .finish()
    }
}

/// Verified bundle returned by [`import_encrypted_bundle`] and [`import_encrypted_bundle_bytes`].
///
/// Contains staged verified payloads and a [`RestorePlan<Planned>`] that must still
/// pass preview, confirmation, and a `PreRestore` safety snapshot before applying.
#[derive(Debug)]
pub struct ImportedBundle {
    /// Source snapshot identifier declared in the bundle header.
    pub snapshot_id: SnapshotId,
    /// Bundle creation timestamp in Unix seconds.
    pub created_at_unix: i64,
    /// Whether the bundle declared or contained Tier-1 credential entries.
    pub contains_credentials: bool,
    /// Whether the bundle declared or contained rotating auth entries.
    pub contains_rotating_auth: bool,
    /// Optional source OS platform recorded by `bak export` (`linux`, `macos`, or `windows`).
    pub source_platform: Option<String>,
    /// Metadata of entries omitted when the bundle was exported.
    pub skipped_credentials: Vec<SkippedExportEntry>,
    /// Verified entries with SHA-256-checked zeroized payloads.
    pub entries: Vec<StagedImportEntry>,
    /// Planned restore state machine ready for preview → confirm → apply.
    pub restore_plan: RestorePlan<Planned>,
}

/// Encodes a sealed [`ExportPlan`] directly through `cipher` and writes only ciphertext
/// atomically (`0600`) via [`SafeFs::write_atomic`].
///
/// No plaintext temporary file is ever written to disk.
///
/// # Errors
///
/// Returns [`CasError`] if any blob is missing/corrupt/mismatched in size, the header or
/// payload exceeds configured caps, encryption fails, or atomic output writing fails.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit port and policy inputs keep storage, cipher, and bounds decoupled"
)]
pub fn export_encrypted_bundle<S, F: SafeFs, C: BundleCipher + 'static>(
    store: &FlatCasStore,
    fs: &F,
    out_root: &VerifiedRoot,
    out_rel: &CanonicalRelPath,
    plan: ExportPlan<S, Sealed>,
    cipher: &C,
    created_at_unix: i64,
    max_bundle_bytes: u64,
) -> Result<EncryptedBundleMeta, CasError> {
    export_encrypted_bundle_with_platform(
        store,
        fs,
        out_root,
        out_rel,
        plan,
        cipher,
        created_at_unix,
        max_bundle_bytes,
        None,
    )
}

/// Seals and atomically writes an `age`-encrypted bundle, optionally recording `source_platform`
/// in the backward-compatible `format_version: 1` header for cross-OS remap preview.
///
/// # Errors
///
/// Returns [`CasError`] if header encoding, blob verification, encryption, or writing fails.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit port, platform tag, and policy inputs keep storage, cipher, and bounds decoupled"
)]
pub fn export_encrypted_bundle_with_platform<S, F: SafeFs, C: BundleCipher + 'static>(
    store: &FlatCasStore,
    fs: &F,
    out_root: &VerifiedRoot,
    out_rel: &CanonicalRelPath,
    plan: ExportPlan<S, Sealed>,
    cipher: &C,
    created_at_unix: i64,
    max_bundle_bytes: u64,
    source_platform: Option<&str>,
) -> Result<EncryptedBundleMeta, CasError> {
    let payload = plan.into_sealed_payload();
    let max_entries = ImportLimits::default().max_entries;
    if payload.entries.len() > max_entries {
        return Err(CoreError::Import(ImportError::TooManyEntries {
            actual: payload.entries.len(),
            limit: max_entries,
        })
        .into());
    }

    let mut ordered_entries = payload.entries;
    ordered_entries.sort_by_key(|entry| entry.path.case_fold_key());

    let prepared = prepare_export_header(
        &payload.snapshot_id,
        created_at_unix,
        payload.contains_credentials,
        &payload.skipped_credentials,
        &ordered_entries,
        max_bundle_bytes,
        source_platform,
    )?;

    let (ciphertext, written_payload_bytes) = stream_encrypted_bundle(
        store,
        fs,
        &ordered_entries,
        &prepared.header_json,
        prepared.header_len_u32,
        &payload.spec,
        cipher,
        max_bundle_bytes,
    )?;

    if let Some(parent) = out_rel.parent() {
        let parent_rel = CanonicalRelPath::parse(parent).map_err(CoreError::from)?;
        fs.ensure_private_dir(out_root, Some(&parent_rel))?;
    }
    fs.write_atomic(out_root, out_rel, &ciphertext, PRIVATE_FILE_MODE)?;
    let ciphertext_sha256 = *crate::ops::sha256_bytes(&ciphertext).as_bytes();

    Ok(EncryptedBundleMeta {
        snapshot_id: payload.snapshot_id,
        created_at_unix,
        entry_count: ordered_entries.len(),
        total_plaintext_bytes: written_payload_bytes,
        ciphertext_bytes: ciphertext.len() as u64,
        ciphertext_sha256,
        contains_credentials: payload.contains_credentials,
        contains_rotating_auth: prepared.contains_rotating_auth,
        skipped_credentials: payload.skipped_credentials,
    })
}

struct PreparedExportHeader {
    header_json: Vec<u8>,
    header_len_u32: u32,
    contains_rotating_auth: bool,
}

fn validate_source_platform(platform: Option<&str>) -> Result<Option<String>, CasError> {
    let Some(raw) = platform else {
        return Ok(None);
    };
    match raw {
        "linux" | "macos" | "windows" => Ok(Some(raw.to_owned())),
        _ => Err(CasError::BundleFormat {
            context: "unsupported source_platform value in bundle metadata".to_owned(),
        }),
    }
}

fn prepare_export_header(
    snapshot_id: &SnapshotId,
    created_at_unix: i64,
    contains_credentials: bool,
    skipped_credentials: &[SkippedExportEntry],
    ordered_entries: &[bak_core::ExportEntry],
    max_bundle_bytes: u64,
    source_platform: Option<&str>,
) -> Result<PreparedExportHeader, CasError> {
    let validated_platform = validate_source_platform(source_platform)?;
    let mut seen_keys = HashSet::with_capacity(ordered_entries.len());
    let mut header_entries = Vec::with_capacity(ordered_entries.len());
    let mut total_plaintext_bytes = 0u64;
    let mut contains_rotating_auth = false;

    for entry in ordered_entries {
        if !seen_keys.insert(entry.path.case_fold_key()) {
            return Err(CasError::BundleFormat {
                context: "duplicate case-folded entry path in export plan".to_owned(),
            });
        }
        if is_rotating_auth(&entry.path) {
            contains_rotating_auth = true;
        }

        match &entry.meta.kind {
            EntryKind::Regular => {
                let digest = entry.meta.digest.ok_or(CasError::MissingBlobDigest)?;
                total_plaintext_bytes = total_plaintext_bytes
                    .checked_add(entry.meta.size)
                    .filter(|&sum| sum <= max_bundle_bytes)
                    .ok_or(CasError::BundleTooLarge {
                        max_bytes: max_bundle_bytes,
                    })?;
                header_entries.push(BundleEntryWire {
                    path: entry.path.as_str(),
                    kind: StoredEntryKind::Regular,
                    size: entry.meta.size,
                    mode: entry.meta.mode,
                    mtime_unix: entry.meta.mtime_unix,
                    sha256: Some(digest.to_hex()),
                    symlink_target: None,
                });
            }
            EntryKind::Symlink { target } => {
                header_entries.push(BundleEntryWire {
                    path: entry.path.as_str(),
                    kind: StoredEntryKind::Symlink,
                    size: target.len() as u64,
                    mode: entry.meta.mode,
                    mtime_unix: entry.meta.mtime_unix,
                    sha256: None,
                    symlink_target: Some(target.as_str()),
                });
            }
        }
    }

    let skipped_wire: Vec<SkippedEntryWire<'_>> = skipped_credentials
        .iter()
        .map(|s| SkippedEntryWire {
            path: s.path.as_str(),
            rule: s.rule.as_ref(),
        })
        .collect();

    let header = BundleHeaderWire {
        format_version: BUNDLE_FORMAT_VERSION,
        snapshot_id: snapshot_id.as_str(),
        created_at_unix,
        contains_credentials,
        contains_rotating_auth,
        source_platform: validated_platform.as_deref(),
        skipped_credentials: skipped_wire,
        entries: header_entries,
    };

    let header_json = serde_json::to_vec(&header).map_err(|_| CasError::Json {
        context: "failed to serialize bundle header".to_owned(),
    })?;
    if header_json.len() > MAX_BUNDLE_HEADER_BYTES {
        return Err(CasError::BundleHeaderTooLarge {
            max_bytes: MAX_BUNDLE_HEADER_BYTES,
        });
    }
    let header_len_u32 =
        u32::try_from(header_json.len()).map_err(|_| CasError::BundleHeaderTooLarge {
            max_bytes: MAX_BUNDLE_HEADER_BYTES,
        })?;

    Ok(PreparedExportHeader {
        header_json,
        header_len_u32,
        contains_rotating_auth,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper forwards explicit store, cipher, and framed header slices"
)]
fn stream_encrypted_bundle<F: SafeFs, C: BundleCipher + 'static>(
    store: &FlatCasStore,
    fs: &F,
    ordered_entries: &[bak_core::ExportEntry],
    header_json: &[u8],
    header_len_u32: u32,
    spec: &bak_core::EncryptionSpec,
    cipher: &C,
    max_bundle_bytes: u64,
) -> Result<(Vec<u8>, u64), CasError> {
    let ciphertext_cap = max_ciphertext_bytes(max_bundle_bytes);
    let sink = CappedWriter::new(Vec::new(), ciphertext_cap);
    stream_encrypted_bundle_to_sink(
        store,
        fs,
        ordered_entries,
        header_json,
        header_len_u32,
        spec,
        cipher,
        max_bundle_bytes,
        sink,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threads explicit store, cipher, framed header slices, and bounded sink"
)]
fn stream_encrypted_bundle_to_sink<F: SafeFs, C: BundleCipher + 'static, W: Write>(
    store: &FlatCasStore,
    fs: &F,
    ordered_entries: &[bak_core::ExportEntry],
    header_json: &[u8],
    header_len_u32: u32,
    spec: &bak_core::EncryptionSpec,
    cipher: &C,
    max_bundle_bytes: u64,
    mut sink: CappedWriter<W>,
) -> Result<(W, u64), CasError> {
    let mut written_payload_bytes = 0u64;

    let stream_result: Result<(), CasError> =
        if let Some(age_cipher) = (cipher as &dyn Any).downcast_ref::<AgeCipher>() {
            let mut enc = age_cipher.encrypt_writer_checked(&mut sink, spec)?;
            let res = write_bundle_frame(
                store,
                fs,
                ordered_entries,
                header_json,
                header_len_u32,
                max_bundle_bytes,
                &mut enc,
                &mut written_payload_bytes,
            );
            let finish_res = enc.finish().map_err(CasError::Cipher);
            res.and(finish_res)
        } else {
            let mut enc = cipher.encrypt_writer(&mut sink, spec)?;
            let res = write_bundle_frame(
                store,
                fs,
                ordered_entries,
                header_json,
                header_len_u32,
                max_bundle_bytes,
                enc.as_mut(),
                &mut written_payload_bytes,
            );
            drop(enc);
            res
        };

    match sink.into_inner() {
        Ok(output) => {
            stream_result?;
            Ok((output, written_payload_bytes))
        }
        Err(err @ CasError::BundleTooLarge { .. }) => Err(err),
        Err(sink_err) => {
            stream_result?;
            Err(sink_err)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper writes framed header and verified blobs into the active cipher stream"
)]
fn write_bundle_frame<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    ordered_entries: &[bak_core::ExportEntry],
    header_json: &[u8],
    header_len_u32: u32,
    max_bundle_bytes: u64,
    enc: &mut dyn Write,
    written_payload_bytes: &mut u64,
) -> Result<(), CasError> {
    write_enc(enc, BUNDLE_MAGIC)?;
    write_enc(enc, &header_len_u32.to_le_bytes())?;
    write_enc(enc, header_json)?;

    for entry in ordered_entries {
        if entry.meta.kind != EntryKind::Regular {
            continue;
        }
        let digest = entry.meta.digest.ok_or(CasError::MissingBlobDigest)?;
        let raw = Zeroizing::new(store.get_blob_verified(fs, &digest)?);
        let actual_len = raw.len() as u64;
        if actual_len != entry.meta.size {
            return Err(CasError::BundleIntegrityMismatch {
                context: "blob byte length does not match manifest metadata".to_owned(),
            });
        }
        *written_payload_bytes = written_payload_bytes
            .checked_add(actual_len)
            .filter(|&sum| sum <= max_bundle_bytes)
            .ok_or(CasError::BundleTooLarge {
                max_bytes: max_bundle_bytes,
            })?;
        write_enc(enc, raw.as_slice())?;
    }
    enc.flush().map_err(|_| {
        CasError::Cipher(bak_core::CipherError::Io {
            context: "failed flushing encrypted bundle stream".to_owned(),
        })
    })
}

/// Exports clean entries from an unsealed plan into `out_root` with mode `0600`.
///
/// Compile-time enforcement requires both `SecretsExcluded` and a [`CleanScanProof`].
/// Relative symlinks are re-verified for root confinement before any file is written.
///
/// # Errors
///
/// Returns [`CasError`] if any symlink escapes the root, any blob is missing/corrupt,
/// or directory/file creation fails.
pub fn export_plain_dir<F: SafeFs>(
    store: &FlatCasStore,
    fs: &F,
    out_root: &VerifiedRoot,
    plan: ExportPlan<SecretsExcluded, Unsealed>,
    clean_proof: CleanScanProof,
) -> Result<usize, CasError> {
    let snapshot_id = plan.snapshot_id().clone();
    let mut entries = plan.into_plain_dir_plan(clean_proof);
    entries.sort_by_key(|entry| entry.path.case_fold_key());

    // Defense in depth: verify symlink confinement, duplicates, and caps before writing.
    let raw_check: Vec<RawImportEntry> = entries
        .iter()
        .map(|entry| RawImportEntry {
            raw_path: entry.path.as_str().to_owned(),
            size: entry.meta.size,
            mode: entry.meta.mode,
            mtime_unix: entry.meta.mtime_unix,
            kind: entry.meta.kind.clone(),
            digest: entry.meta.digest,
        })
        .collect();
    let _verified = ImportBundle::new(snapshot_id)
        .verify(&ImportLimits::default(), raw_check, false)
        .map_err(CoreError::from)?;

    fs.ensure_private_dir(out_root, None)?;

    for entry in &entries {
        if let Some(parent) = entry.path.parent() {
            let parent_rel = CanonicalRelPath::parse(parent).map_err(CoreError::from)?;
            fs.ensure_private_dir(out_root, Some(&parent_rel))?;
        }
        match &entry.meta.kind {
            EntryKind::Regular => {
                let digest = entry.meta.digest.ok_or(CasError::MissingBlobDigest)?;
                let raw = Zeroizing::new(store.get_blob_verified(fs, &digest)?);
                if raw.len() as u64 != entry.meta.size {
                    return Err(CasError::BundleIntegrityMismatch {
                        context: "blob byte length does not match manifest metadata".to_owned(),
                    });
                }
                fs.write_atomic(out_root, &entry.path, raw.as_slice(), PRIVATE_FILE_MODE)?;
            }
            EntryKind::Symlink { target } => {
                match fs.remove_file(out_root, &entry.path) {
                    Ok(()) | Err(bak_core::FsError::NotFound) => {}
                    Err(err) => return Err(CasError::Fs(err)),
                }
                fs.create_symlink_relative(out_root, &entry.path, target)?;
            }
        }
    }

    Ok(entries.len())
}

/// Reads an encrypted bundle from `in_root`/`in_rel`, verifies bounds before reading,
/// decrypts, validates every entry, and returns staged payloads + [`RestorePlan<Planned>`].
///
/// # Errors
///
/// Returns [`CasError`] if the encrypted file exceeds the capped ciphertext size, fails
/// decryption/authentication, violates framing or [`ImportLimits`], holds unapproved
/// credentials, or fails SHA-256 verification.
pub fn import_encrypted_bundle<F: SafeFs, C: BundleCipher>(
    fs: &F,
    in_root: &VerifiedRoot,
    in_rel: &CanonicalRelPath,
    cipher: &C,
    decryption_spec: &DecryptionSpec,
    limits: &ImportLimits,
    include_credentials: bool,
) -> Result<ImportedBundle, CasError> {
    let meta = fs.metadata(in_root, in_rel)?;
    let max_cipher = max_ciphertext_bytes(limits.max_total_bytes);
    if meta.size > max_cipher {
        return Err(CasError::BundleTooLarge {
            max_bytes: limits.max_total_bytes,
        });
    }
    let ciphertext = fs.read_file(in_root, in_rel)?;
    import_encrypted_bundle_bytes(
        &ciphertext,
        cipher,
        decryption_spec,
        limits,
        include_credentials,
    )
}

/// Decrypts, decodes, and strictly verifies a framed `BAKBUNDLE\x02` byte slice.
///
/// Fails closed without allocating payload buffers when credential opt-in is missing,
/// header bounds are exceeded, or any path/symlink check fails.
///
/// # Errors
///
/// Returns [`CasError`] on authentication failure, bad magic/version, oversized header or
/// payload, traversal/escaping symlink, credential opt-in violation, SHA-256 mismatch,
/// or trailing unexpected bytes.
pub fn import_encrypted_bundle_bytes<C: BundleCipher>(
    ciphertext: &[u8],
    cipher: &C,
    decryption_spec: &DecryptionSpec,
    limits: &ImportLimits,
    include_credentials: bool,
) -> Result<ImportedBundle, CasError> {
    let max_cipher = max_ciphertext_bytes(limits.max_total_bytes);
    if ciphertext.len() as u64 > max_cipher {
        return Err(CasError::BundleTooLarge {
            max_bytes: limits.max_total_bytes,
        });
    }

    let mut cursor = Cursor::new(ciphertext);
    let mut dec = cipher.decrypt_reader(&mut cursor, decryption_spec)?;
    let header = read_bundle_header(dec.as_mut())?;
    let snapshot_id = SnapshotId::parse(&header.snapshot_id).map_err(CoreError::from)?;

    if (header.contains_credentials || header.contains_rotating_auth) && !include_credentials {
        return Err(CoreError::Import(ImportError::CredentialsRequireOptIn).into());
    }
    if header.entries.len() > limits.max_entries {
        return Err(CoreError::Import(ImportError::TooManyEntries {
            actual: header.entries.len(),
            limit: limits.max_entries,
        })
        .into());
    }

    let skipped_credentials = parse_skipped_entries(header.skipped_credentials)?;
    let raw_entries = parse_raw_import_entries(header.entries)?;

    let verified_bundle = ImportBundle::new(snapshot_id.clone())
        .verify(limits, raw_entries, include_credentials)
        .map_err(CoreError::from)?;

    let (staged, has_rotating_auth) = read_staged_entries(
        dec.as_mut(),
        verified_bundle.entries(),
        limits.max_file_bytes,
        include_credentials,
    )?;

    let mut trailing = [0u8; 1];
    let extra = dec
        .read(&mut trailing)
        .map_err(|_| CasError::BundleFormat {
            context: "failed verifying end of decrypted bundle stream".to_owned(),
        })?;
    if extra > 0 {
        return Err(CasError::BundleFormat {
            context: "unexpected trailing bytes after last entry payload".to_owned(),
        });
    }

    let contains_credentials =
        header.contains_credentials || verified_bundle.contains_credentials();
    let contains_rotating_auth = header.contains_rotating_auth || has_rotating_auth;
    let restore_plan = verified_bundle
        .into_restore_plan()
        .map_err(CoreError::from)?;

    let source_platform = validate_source_platform(header.source_platform.as_deref())?;
    Ok(ImportedBundle {
        snapshot_id,
        created_at_unix: header.created_at_unix,
        contains_credentials,
        contains_rotating_auth,
        source_platform,
        skipped_credentials,
        entries: staged,
        restore_plan,
    })
}

fn read_bundle_header(reader: &mut dyn Read) -> Result<BundleHeaderOwned, CasError> {
    let magic = read_exact_vec(reader, BUNDLE_MAGIC.len(), "truncated bundle magic")?;
    if magic.as_slice() != BUNDLE_MAGIC {
        return Err(CasError::BundleFormat {
            context: "invalid bundle magic".to_owned(),
        });
    }

    let header_len_bytes = read_exact_vec(reader, 4, "truncated bundle header length")?;
    let header_len_arr: [u8; 4] =
        header_len_bytes
            .as_slice()
            .try_into()
            .map_err(|_| CasError::BundleFormat {
                context: "invalid bundle header length".to_owned(),
            })?;
    let header_len = u32::from_le_bytes(header_len_arr) as usize;
    if header_len == 0 {
        return Err(CasError::BundleFormat {
            context: "bundle header length is zero".to_owned(),
        });
    }
    if header_len > MAX_BUNDLE_HEADER_BYTES {
        return Err(CasError::BundleHeaderTooLarge {
            max_bytes: MAX_BUNDLE_HEADER_BYTES,
        });
    }

    let header_bytes = read_exact_vec(reader, header_len, "truncated bundle header")?;
    let header: BundleHeaderOwned =
        serde_json::from_slice(&header_bytes).map_err(|err| CasError::Json {
            context: format!(
                "invalid bundle header json at line {} column {}",
                err.line(),
                err.column()
            ),
        })?;

    if header.format_version != BUNDLE_FORMAT_VERSION {
        return Err(CasError::UnsupportedBundleVersion {
            version: header.format_version,
        });
    }
    Ok(header)
}

fn parse_skipped_entries(
    raw_skipped: Vec<SkippedEntryOwned>,
) -> Result<Vec<SkippedExportEntry>, CasError> {
    let mut skipped_credentials = Vec::with_capacity(raw_skipped.len());
    for skipped in raw_skipped {
        let path = CanonicalRelPath::parse(&skipped.path)
            .map_err(|err| CoreError::Import(ImportError::InvalidPath(err)))?;
        skipped_credentials.push(SkippedExportEntry {
            path,
            rule: std::borrow::Cow::Owned(skipped.rule),
        });
    }
    Ok(skipped_credentials)
}

fn parse_raw_import_entries(
    raw_items: Vec<BundleEntryOwned>,
) -> Result<Vec<RawImportEntry>, CasError> {
    let mut raw_entries = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let (kind, digest) = match raw.kind {
            StoredEntryKind::Regular => {
                if raw.symlink_target.is_some() {
                    return Err(CasError::BundleFormat {
                        context: "regular entry must not carry symlink_target".to_owned(),
                    });
                }
                let hex = raw.sha256.ok_or_else(|| CasError::BundleFormat {
                    context: "regular entry is missing sha256 digest".to_owned(),
                })?;
                let parsed =
                    BlobDigest::parse_hex(HashAlgorithm::Sha256, &hex).map_err(CoreError::from)?;
                (EntryKind::Regular, Some(parsed))
            }
            StoredEntryKind::Symlink => {
                if raw.sha256.is_some() {
                    return Err(CasError::BundleFormat {
                        context: "symlink entry must not carry sha256 digest".to_owned(),
                    });
                }
                let target = raw.symlink_target.ok_or_else(|| CasError::BundleFormat {
                    context: "symlink entry is missing symlink_target".to_owned(),
                })?;
                if raw.size != target.len() as u64 {
                    return Err(CasError::BundleFormat {
                        context: "symlink entry size does not match target length".to_owned(),
                    });
                }
                (EntryKind::Symlink { target }, None)
            }
        };

        raw_entries.push(RawImportEntry {
            raw_path: raw.path,
            size: raw.size,
            mode: raw.mode,
            mtime_unix: raw.mtime_unix,
            kind,
            digest,
        });
    }
    Ok(raw_entries)
}

fn read_staged_entries(
    reader: &mut dyn Read,
    entries: &[VerifiedImportEntry],
    max_file_bytes: u64,
    include_credentials: bool,
) -> Result<(Vec<StagedImportEntry>, bool), CasError> {
    let mut staged = Vec::with_capacity(entries.len());
    let mut has_rotating_auth = false;

    for entry in entries {
        if is_rotating_auth(&entry.path) {
            if !include_credentials {
                return Err(CoreError::Import(ImportError::CredentialsRequireOptIn).into());
            }
            has_rotating_auth = true;
        }
        let payload = match entry.meta.kind {
            EntryKind::Regular => {
                let expected = entry.meta.digest.ok_or(CasError::MissingBlobDigest)?;
                let len =
                    usize::try_from(entry.meta.size).map_err(|_| CasError::BundleTooLarge {
                        max_bytes: max_file_bytes,
                    })?;
                let bytes = Zeroizing::new(read_exact_vec(reader, len, "truncated entry payload")?);
                let actual = sha256_bytes(bytes.as_slice());
                if actual != expected {
                    return Err(CasError::BundleIntegrityMismatch {
                        context: format!("sha256 mismatch for {}", expected.short_hex8()),
                    });
                }
                Some(bytes)
            }
            EntryKind::Symlink { .. } => None,
        };
        staged.push(StagedImportEntry {
            entry: entry.clone(),
            payload,
        });
    }

    Ok((staged, has_rotating_auth))
}

#[derive(Serialize)]
struct BundleHeaderWire<'a> {
    format_version: u32,
    snapshot_id: &'a str,
    created_at_unix: i64,
    contains_credentials: bool,
    contains_rotating_auth: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_platform: Option<&'a str>,
    skipped_credentials: Vec<SkippedEntryWire<'a>>,
    entries: Vec<BundleEntryWire<'a>>,
}

#[derive(Serialize)]
struct SkippedEntryWire<'a> {
    path: &'a str,
    rule: &'a str,
}

#[derive(Serialize)]
struct BundleEntryWire<'a> {
    path: &'a str,
    kind: StoredEntryKind,
    size: u64,
    mode: u32,
    mtime_unix: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symlink_target: Option<&'a str>,
}

#[derive(Deserialize)]
struct BundleHeaderOwned {
    format_version: u32,
    snapshot_id: String,
    created_at_unix: i64,
    contains_credentials: bool,
    contains_rotating_auth: bool,
    #[serde(default)]
    source_platform: Option<String>,
    #[serde(default)]
    skipped_credentials: Vec<SkippedEntryOwned>,
    entries: Vec<BundleEntryOwned>,
}

#[derive(Deserialize)]
struct SkippedEntryOwned {
    path: String,
    rule: String,
}

#[derive(Deserialize)]
struct BundleEntryOwned {
    path: String,
    kind: StoredEntryKind,
    size: u64,
    mode: u32,
    #[serde(default)]
    mtime_unix: i64,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    symlink_target: Option<String>,
}

struct CappedWriter<W = Vec<u8>> {
    inner: W,
    written: u64,
    max_bytes: u64,
    exceeded: bool,
    sink_error: Option<io::ErrorKind>,
}

impl<W> CappedWriter<W> {
    const fn new(inner: W, max_bytes: u64) -> Self {
        Self {
            inner,
            written: 0,
            max_bytes,
            exceeded: false,
            sink_error: None,
        }
    }

    fn into_inner(self) -> Result<W, CasError> {
        if self.exceeded {
            return Err(CasError::BundleTooLarge {
                max_bytes: self.max_bytes,
            });
        }
        if let Some(kind) = self.sink_error {
            return Err(CasError::Cipher(bak_core::CipherError::Io {
                context: format!("failed finalizing encrypted bundle stream ({kind:?})"),
            }));
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for CappedWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self.written.checked_add(data.len() as u64);
        if next.is_none_or(|sum| sum > self.max_bytes) {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bundle ciphertext limit exceeded",
            ));
        }
        match self.inner.write(data) {
            Ok(n) => {
                self.written = self.written.saturating_add(n as u64);
                Ok(n)
            }
            Err(err) => {
                if self.sink_error.is_none() {
                    self.sink_error = Some(err.kind());
                }
                Err(err)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.inner.flush() {
            Ok(()) => Ok(()),
            Err(err) => {
                if self.sink_error.is_none() {
                    self.sink_error = Some(err.kind());
                }
                Err(err)
            }
        }
    }
}

fn write_enc(writer: &mut dyn Write, data: &[u8]) -> Result<(), CasError> {
    writer.write_all(data).map_err(|_| {
        CasError::Cipher(bak_core::CipherError::Io {
            context: "failed writing encrypted bundle stream".to_owned(),
        })
    })
}

fn read_exact_vec(
    reader: &mut dyn Read,
    expected_len: usize,
    eof_context: &'static str,
) -> Result<Vec<u8>, CasError> {
    let mut limited = reader.take(expected_len as u64);
    let mut out = Vec::with_capacity(expected_len.min(CHUNK_BYTES));
    let mut buf = [0u8; CHUNK_BYTES];
    let mut remaining = expected_len;

    while remaining > 0 {
        let chunk_max = remaining.min(CHUNK_BYTES);
        let n = limited
            .read(&mut buf[..chunk_max])
            .map_err(|_| CasError::BundleFormat {
                context: "failed reading decrypted bundle stream".to_owned(),
            })?;
        if n == 0 {
            return Err(CasError::BundleFormat {
                context: eof_context.to_owned(),
            });
        }
        out.extend_from_slice(&buf[..n]);
        remaining -= n;
    }

    Ok(out)
}

const fn max_ciphertext_bytes(max_plaintext_bytes: u64) -> u64 {
    // Allow framing slack for the age PQ stanza, JSON header, AEAD chunk tags,
    // and ASCII armor (64 base64 chars + CRLF per 48 raw bytes).
    let framed = max_plaintext_bytes
        .saturating_add(MAX_BUNDLE_HEADER_BYTES as u64)
        .saturating_add(64 * 1024);
    let chunks = framed / (64 * 1024) + 1;
    let binary = framed.saturating_add(chunks.saturating_mul(16));
    (binary.saturating_mul(66) / 48).saturating_add(4096)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bak_core::{CipherError, EncryptionSpec, FsError, LockGuard};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailOnDropCipher {
        flush_called: Arc<AtomicBool>,
    }

    struct FailOnDropWriter<'a> {
        out: &'a mut dyn Write,
        flush_called: Arc<AtomicBool>,
    }

    impl Write for FailOnDropWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.out.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flush_called.store(true, Ordering::SeqCst);
            self.out.flush()
        }
    }

    impl Drop for FailOnDropWriter<'_> {
        fn drop(&mut self) {
            // Simulate a silent finalization write failure inside `Drop`.
            let _ = self.out.write(b"trailer");
        }
    }

    impl BundleCipher for FailOnDropCipher {
        fn encrypt_writer<'a>(
            &self,
            out: &'a mut dyn Write,
            _spec: &EncryptionSpec,
        ) -> Result<Box<dyn Write + 'a>, CipherError> {
            Ok(Box::new(FailOnDropWriter {
                out,
                flush_called: Arc::clone(&self.flush_called),
            }))
        }

        fn decrypt_reader<'a>(
            &self,
            _input: &'a mut dyn Read,
            _spec: &DecryptionSpec,
        ) -> Result<Box<dyn Read + 'a>, CipherError> {
            Err(CipherError::AuthenticationFailed)
        }
    }

    struct FailOnTrailerSink {
        buf: Vec<u8>,
    }

    impl Write for FailOnTrailerSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data == b"trailer" {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "trailer failed"));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct EmptyFs;

    impl SafeFs for EmptyFs {
        fn read_file(&self, _: &VerifiedRoot, _: &CanonicalRelPath) -> Result<Vec<u8>, FsError> {
            Err(FsError::NotFound)
        }

        fn write_atomic(
            &self,
            _: &VerifiedRoot,
            _: &CanonicalRelPath,
            _: &[u8],
            _: u32,
        ) -> Result<(), FsError> {
            Ok(())
        }

        fn read_link(&self, _: &VerifiedRoot, _: &CanonicalRelPath) -> Result<String, FsError> {
            Err(FsError::NotFound)
        }

        fn list_dir(
            &self,
            _: &VerifiedRoot,
            _: Option<&CanonicalRelPath>,
        ) -> Result<Vec<bak_core::DirEntry>, FsError> {
            Ok(Vec::new())
        }

        fn remove_file(&self, _: &VerifiedRoot, _: &CanonicalRelPath) -> Result<(), FsError> {
            Ok(())
        }

        fn metadata(
            &self,
            _: &VerifiedRoot,
            _: &CanonicalRelPath,
        ) -> Result<bak_core::EntryMeta, FsError> {
            Err(FsError::NotFound)
        }

        fn ensure_private_dir(
            &self,
            _: &VerifiedRoot,
            _: Option<&CanonicalRelPath>,
        ) -> Result<(), FsError> {
            Ok(())
        }

        fn try_lock_exclusive(
            &self,
            _: &VerifiedRoot,
            _: &CanonicalRelPath,
        ) -> Result<LockGuard, FsError> {
            Ok(LockGuard::new(|| {}))
        }

        fn create_symlink_relative(
            &self,
            _: &VerifiedRoot,
            _: &CanonicalRelPath,
            _: &str,
        ) -> Result<(), FsError> {
            Ok(())
        }
    }

    #[test]
    fn stream_encrypted_bundle_should_error_on_non_cap_finalization_sink_failure() {
        let store =
            FlatCasStore::new(VerifiedRoot::from_checked_string("/store".to_owned()).unwrap());
        let flush_called = Arc::new(AtomicBool::new(false));
        let cipher = FailOnDropCipher {
            flush_called: Arc::clone(&flush_called),
        };
        let sink = CappedWriter::new(FailOnTrailerSink { buf: Vec::new() }, 4096);
        let res = stream_encrypted_bundle_to_sink(
            &store,
            &EmptyFs,
            &[],
            b"{}",
            2,
            &EncryptionSpec::Recipient("unused".to_owned()),
            &cipher,
            1024,
            sink,
        );
        assert!(flush_called.load(Ordering::SeqCst));
        let err = res
            .err()
            .expect("finalization sink failure must return Err");
        assert!(matches!(err, CasError::Cipher(CipherError::Io { .. })));
    }

    // Sink that arms on the first flush, which happens at the end of
    // `write_bundle_frame` right before finalization.
    struct ArmOnFlushSink {
        buf: Vec<u8>,
        armed: Arc<AtomicBool>,
    }

    impl Write for ArmOnFlushSink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.armed.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "finish failed"));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.armed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn stream_encrypted_bundle_should_finalize_age_cipher_via_checked_finish() {
        let (_, recipient) = crate::generate_pq_keypair();
        let store =
            FlatCasStore::new(VerifiedRoot::from_checked_string("/store".to_owned()).unwrap());
        let armed = Arc::new(AtomicBool::new(false));
        let sink = CappedWriter::new(
            ArmOnFlushSink {
                buf: Vec::new(),
                armed: Arc::clone(&armed),
            },
            16 * 1024,
        );
        let cipher = crate::AgeCipher::armored();
        let res = stream_encrypted_bundle_to_sink(
            &store,
            &EmptyFs,
            &[],
            b"{}",
            2,
            &EncryptionSpec::Recipient(recipient),
            &cipher,
            1024,
            sink,
        );
        assert!(armed.load(Ordering::SeqCst));
        let err = res.err().expect("age finalization failure must return Err");
        assert!(
            matches!(
                &err,
                CasError::Cipher(CipherError::Io { context })
                    if context == "failed finalizing age encrypted stream"
            ),
            "expected explicit AgeEncryptWriter::finish error, got: {err:?}"
        );
    }
}
