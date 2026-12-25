//! Hardened, root-scoped, symlink-safe [`SafeFs`] implementation.
//!
//! On Unix, every traversal segment is opened via `rustix::fs::openat` with
//! `O_NOFOLLOW | O_DIRECTORY`, and atomic writes create a private `0600` temp
//! file anchored to the verified parent directory descriptor before writing
//! bytes, syncing (`fcntl_fullfsync` on Apple platforms, `fsync` elsewhere),
//! renaming with `renameat`, and syncing the parent directory.
//!
//! On Windows, reads share `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`,
//! reparse points are rejected before treating entries as regular files or
//! directories, atomic overwrites retry `ReplaceFileW` with bounded backoff on
//! `ERROR_SHARING_VIOLATION`, and `create_symlink_relative` returns
//! [`FsError::Unsupported`].

use std::path::Path;

use bak_core::error::FsError;
use bak_core::ports::SafeFs;
use bak_core::types::{CanonicalRelPath, VerifiedRoot};

/// Production OS filesystem adapter implementing [`SafeFs`].
#[derive(Debug, Default, Clone, Copy)]
pub struct OsFs;

impl OsFs {
    /// Creates a stateless [`OsFs`] adapter.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Canonicalizes and validates that `path` refers to an existing directory.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if `path` does not exist, is not a directory, is not
    /// valid UTF-8, or fails canonicalization.
    pub fn verify_root(path: &Path) -> Result<VerifiedRoot, FsError> {
        let canonical =
            std::fs::canonicalize(path).map_err(|err| map_io_error("verify root", &err))?;
        let meta = std::fs::symlink_metadata(&canonical)
            .map_err(|err| map_io_error("verify root metadata", &err))?;
        if !meta.is_dir() {
            return Err(FsError::Io {
                context: "verify root: path is not a directory".to_owned(),
            });
        }
        let utf8 = canonical.to_str().ok_or_else(|| FsError::Io {
            context: "verify root: path is not valid utf-8".to_owned(),
        })?;
        VerifiedRoot::from_checked_string(utf8.to_owned()).map_err(|_| FsError::Io {
            context: "verify root: canonical path rejected".to_owned(),
        })
    }
}

/// Validates that a symlink target is strictly relative and stays inside the root
/// when resolved lexically from `rel`'s parent directory.
///
/// # Errors
///
/// Returns [`FsError::SymlinkRefused`] when `target` is empty, contains control
/// characters, uses absolute/drive/UNC prefixes, or traverses above the root.
pub(crate) fn validate_relative_symlink_target(
    rel: &CanonicalRelPath,
    target: &str,
) -> Result<(), FsError> {
    if target.is_empty() || target.chars().any(char::is_control) {
        return Err(FsError::SymlinkRefused);
    }
    if target.starts_with('/') || target.starts_with('\\') {
        return Err(FsError::SymlinkRefused);
    }
    let bytes = target.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(FsError::SymlinkRefused);
    }

    let mut depth = rel
        .parent()
        .map_or(0usize, |parent| parent.split('/').count());
    let normalized = target.replace('\\', "/");
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if depth == 0 {
                    return Err(FsError::SymlinkRefused);
                }
                depth -= 1;
            }
            _ => {
                depth += 1;
            }
        }
    }
    Ok(())
}

/// Maps a standard I/O error into a redacted [`FsError`] without leaking paths.
fn map_io_error(op: &str, err: &std::io::Error) -> FsError {
    match err.kind() {
        std::io::ErrorKind::NotFound => FsError::NotFound,
        std::io::ErrorKind::PermissionDenied => FsError::PermissionDenied,
        std::io::ErrorKind::WouldBlock => FsError::WouldBlock,
        _ => FsError::Io {
            context: format!("{op}: {:?}", err.kind()),
        },
    }
}

/// Writes `bytes` atomically to `path` with owner-only temp creation (`0600` on
/// Unix before writing) and target permission `mode`.
///
/// Used internally by scheduler unit/plist/XML writers so unit files stay
/// durable without touching unrelated roots.
///
/// # Errors
///
/// Returns [`FsError`] if verifying the parent directory, writing, syncing, or
/// persisting the file fails.
pub(crate) fn write_file_atomic_in_dir(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), FsError> {
    std::fs::create_dir_all(dir).map_err(|err| map_io_error("create parent directory", &err))?;
    let root = OsFs::verify_root(dir)?;
    let rel = CanonicalRelPath::parse(file_name).map_err(|_| FsError::Io {
        context: "atomic write: invalid file name".to_owned(),
    })?;
    let fs = OsFs::new();
    fs.ensure_private_dir(&root, None)?;
    fs.write_atomic(&root, &rel, bytes, mode)
}

#[cfg(unix)]
mod imp {
    use std::collections::hash_map::RandomState;
    use std::ffi::OsStr;
    use std::fs::{File, TryLockError};
    use std::hash::{BuildHasher, Hasher};
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use bak_core::error::FsError;
    use bak_core::ports::{DirEntry, LockGuard, SafeFs};
    use bak_core::types::{CanonicalRelPath, EntryKind, EntryMeta, VerifiedRoot};
    use rustix::fd::OwnedFd;
    use rustix::fs::{
        AtFlags, Dir, FileType, Mode, OFlags, Stat, fchmod, fstat, fsync, mkdirat, openat,
        readlinkat, renameat, statat, symlinkat, unlinkat,
    };
    use rustix::io::Errno;

    use super::{OsFs, validate_relative_symlink_target};

    const PRIVATE_DIR_MODE: u32 = 0o700;
    const PRIVATE_FILE_MODE: u32 = 0o600;
    const MAX_TEMP_ATTEMPTS: u32 = 32;

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Guards an unpersisted temp entry inside a verified parent directory fd.
    struct TempEntryGuard<'a> {
        parent_fd: &'a OwnedFd,
        name: String,
        armed: bool,
    }

    impl Drop for TempEntryGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = unlinkat(self.parent_fd, self.name.as_str(), AtFlags::empty());
            }
        }
    }

    fn map_errno(op: &str, err: Errno) -> FsError {
        match err {
            Errno::NOENT => FsError::NotFound,
            Errno::ACCESS | Errno::PERM => FsError::PermissionDenied,
            Errno::LOOP => FsError::SymlinkRefused,
            Errno::AGAIN => FsError::WouldBlock,
            _ => FsError::Io {
                context: format!("{op}: errno {}", err.raw_os_error()),
            },
        }
    }

    fn open_root_fd(root: &VerifiedRoot) -> Result<OwnedFd, FsError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        openat(rustix::fs::CWD, root.as_str(), flags, Mode::empty())
            .map_err(|err| map_errno("open root", err))
    }

    fn is_symlink_entry(dir_fd: &OwnedFd, segment: &str) -> bool {
        statat(dir_fd, segment, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|st| file_type_from_stat(&st) == FileType::Symlink)
    }

    fn open_dir_segment(
        dir_fd: &OwnedFd,
        segment: &str,
        create_missing: bool,
        dir_mode: u32,
        enforce_mode: bool,
    ) -> Result<OwnedFd, FsError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let open_res = openat(dir_fd, segment, flags, Mode::empty());
        let child_fd = match open_res {
            Ok(fd) => fd,
            Err(Errno::NOENT) if create_missing => {
                match mkdirat(dir_fd, segment, Mode::from_raw_mode(dir_mode & 0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(map_errno("create directory", err)),
                }
                let created = openat(dir_fd, segment, flags, Mode::empty()).map_err(|err| {
                    if err == Errno::NOTDIR && is_symlink_entry(dir_fd, segment) {
                        FsError::SymlinkRefused
                    } else {
                        map_errno("open created directory", err)
                    }
                })?;
                fchmod(&created, Mode::from_raw_mode(dir_mode & 0o777))
                    .map_err(|err| map_errno("chmod created directory", err))?;
                return Ok(created);
            }
            Err(Errno::NOTDIR) if is_symlink_entry(dir_fd, segment) => {
                return Err(FsError::SymlinkRefused);
            }
            Err(err) => return Err(map_errno("open directory segment", err)),
        };

        if enforce_mode {
            fchmod(&child_fd, Mode::from_raw_mode(dir_mode & 0o777))
                .map_err(|err| map_errno("chmod directory", err))?;
        }
        Ok(child_fd)
    }

    fn open_parent_dir<'a>(
        root: &VerifiedRoot,
        rel: &'a CanonicalRelPath,
        create_missing: bool,
    ) -> Result<(OwnedFd, &'a str), FsError> {
        let mut dir_fd = open_root_fd(root)?;
        let mut segments = rel.as_str().split('/');
        let Some(mut current) = segments.next() else {
            return Err(FsError::Io {
                context: "resolve path: empty relative path".to_owned(),
            });
        };

        for next in segments {
            dir_fd = open_dir_segment(&dir_fd, current, create_missing, PRIVATE_DIR_MODE, false)?;
            current = next;
        }
        Ok((dir_fd, current))
    }

    fn open_target_dir(
        root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
        create_missing: bool,
        enforce_leaf_mode: bool,
    ) -> Result<OwnedFd, FsError> {
        let mut dir_fd = open_root_fd(root)?;
        let Some(rel_path) = rel else {
            if enforce_leaf_mode {
                fchmod(&dir_fd, Mode::from_raw_mode(PRIVATE_DIR_MODE))
                    .map_err(|err| map_errno("chmod root directory", err))?;
            }
            return Ok(dir_fd);
        };

        let segments: Vec<&str> = rel_path.as_str().split('/').collect();
        let last_idx = segments.len().saturating_sub(1);
        for (idx, segment) in segments.into_iter().enumerate() {
            let enforce = enforce_leaf_mode && idx == last_idx;
            dir_fd = open_dir_segment(&dir_fd, segment, create_missing, PRIVATE_DIR_MODE, enforce)?;
        }
        Ok(dir_fd)
    }

    fn next_temp_name(leaf: &str) -> String {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = RandomState::new().build_hasher().finish();
        format!(".bak-tmp-{pid}-{seq}-{nonce:016x}-{leaf}")
            .chars()
            .take(128)
            .collect()
    }

    fn sync_file_durable(file: &File) -> Result<(), FsError> {
        #[cfg(target_os = "macos")]
        {
            rustix::fs::fcntl_fullfsync(file)
                .map_err(|err| map_errno("fullfsync temp file", err))?;
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        {
            fsync(file).map_err(|err| map_errno("fsync temp file", err))
        }
    }

    fn file_type_from_stat(st: &Stat) -> FileType {
        #[expect(
            clippy::useless_conversion,
            reason = "st_mode is u16 on macOS/BSD and u32 on Linux"
        )]
        let raw_mode: u32 = u32::from(st.st_mode);
        FileType::from_raw_mode(raw_mode)
    }

    fn stat_mode(st: &Stat) -> u32 {
        #[expect(
            clippy::useless_conversion,
            reason = "st_mode is u16 on macOS/BSD and u32 on Linux"
        )]
        let raw_mode: u32 = u32::from(st.st_mode);
        raw_mode & 0o7777
    }

    fn stat_size(st: &Stat) -> u64 {
        u64::try_from(st.st_size).unwrap_or(0)
    }

    fn stat_mtime(st: &Stat) -> i64 {
        #[expect(
            clippy::useless_conversion,
            reason = "st_mtime width varies across Unix targets"
        )]
        let mtime: i64 = i64::from(st.st_mtime);
        mtime
    }

    fn read_link_from_dir(parent_fd: &OwnedFd, leaf: &str) -> Result<String, FsError> {
        let target = readlinkat(parent_fd, leaf, Vec::new()).map_err(|err| {
            if err == Errno::INVAL {
                FsError::Io {
                    context: "read link: entry is not a symlink".to_owned(),
                }
            } else {
                map_errno("read link", err)
            }
        })?;
        let os_target = OsStr::from_bytes(target.as_bytes());
        os_target
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| FsError::Io {
                context: "read link: target is not valid utf-8".to_owned(),
            })
    }

    fn create_private_temp(parent_fd: &OwnedFd, leaf: &str) -> Result<(OwnedFd, String), FsError> {
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let candidate = next_temp_name(leaf);
            match openat(
                parent_fd,
                candidate.as_str(),
                flags,
                Mode::from_raw_mode(PRIVATE_FILE_MODE),
            ) {
                Ok(fd) => return Ok((fd, candidate)),
                Err(Errno::EXIST) => {}
                Err(err) => return Err(map_errno("create temp file", err)),
            }
        }
        Err(FsError::Io {
            context: "create temp file: exhausted unique temp names".to_owned(),
        })
    }

    impl SafeFs for OsFs {
        fn read_file(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<Vec<u8>, FsError> {
            let (parent_fd, leaf) = open_parent_dir(root, rel, false)?;
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file_fd = openat(&parent_fd, leaf, flags, Mode::empty())
                .map_err(|err| map_errno("open file for read", err))?;
            let st = fstat(&file_fd).map_err(|err| map_errno("stat open file", err))?;
            if file_type_from_stat(&st) != FileType::RegularFile {
                return Err(FsError::Io {
                    context: "read file: entry is not a regular file".to_owned(),
                });
            }
            let mut file = File::from(file_fd);
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|err| super::map_io_error("read file", &err))?;
            Ok(buf)
        }

        fn write_atomic(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
            data: &[u8],
            mode: u32,
        ) -> Result<(), FsError> {
            let (parent_fd, leaf) = open_parent_dir(root, rel, true)?;
            let (tmp_fd, tmp_name) = create_private_temp(&parent_fd, leaf)?;
            let mut guard = TempEntryGuard {
                parent_fd: &parent_fd,
                name: tmp_name,
                armed: true,
            };

            // Enforce private 0600 mode before writing any bytes, regardless of umask.
            fchmod(&tmp_fd, Mode::from_raw_mode(PRIVATE_FILE_MODE))
                .map_err(|err| map_errno("chmod temp file private", err))?;

            let mut tmp_file = File::from(tmp_fd);
            tmp_file
                .write_all(data)
                .map_err(|err| super::map_io_error("write temp file", &err))?;

            let target_mode = mode & 0o777;
            if target_mode != PRIVATE_FILE_MODE {
                fchmod(&tmp_file, Mode::from_raw_mode(target_mode))
                    .map_err(|err| map_errno("chmod temp file target mode", err))?;
            }

            sync_file_durable(&tmp_file)?;
            drop(tmp_file);

            renameat(&parent_fd, guard.name.as_str(), &parent_fd, leaf)
                .map_err(|err| map_errno("rename temp file", err))?;
            guard.armed = false;

            fsync(&parent_fd).map_err(|err| map_errno("fsync parent directory", err))?;
            Ok(())
        }

        fn read_link(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<String, FsError> {
            let (parent_fd, leaf) = open_parent_dir(root, rel, false)?;
            read_link_from_dir(&parent_fd, leaf)
        }

        fn list_dir(
            &self,
            root: &VerifiedRoot,
            rel: Option<&CanonicalRelPath>,
        ) -> Result<Vec<DirEntry>, FsError> {
            let dir_fd = open_target_dir(root, rel, false, false)?;
            let dir = Dir::read_from(&dir_fd).map_err(|err| map_errno("read directory", err))?;
            let mut entries = Vec::new();
            for item in dir {
                let entry = item.map_err(|err| map_errno("iterate directory", err))?;
                let name_bytes = entry.file_name().to_bytes();
                if name_bytes == b"." || name_bytes == b".." {
                    continue;
                }
                let name = OsStr::from_bytes(name_bytes)
                    .to_str()
                    .ok_or_else(|| FsError::Io {
                        context: "list dir: entry name is not valid utf-8".to_owned(),
                    })?
                    .to_owned();
                let st = statat(&dir_fd, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|err| map_errno("stat directory entry", err))?;
                let ftype = file_type_from_stat(&st);
                entries.push(DirEntry {
                    name,
                    is_dir: ftype == FileType::Directory,
                    is_symlink: ftype == FileType::Symlink,
                    size: stat_size(&st),
                    mode: stat_mode(&st),
                    mtime_unix: stat_mtime(&st),
                });
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        }

        fn remove_file(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<(), FsError> {
            let (parent_fd, leaf) = open_parent_dir(root, rel, false)?;
            let st = statat(&parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|err| map_errno("stat file for removal", err))?;
            if file_type_from_stat(&st) == FileType::Directory {
                return Err(FsError::Io {
                    context: "remove file: entry is a directory".to_owned(),
                });
            }
            unlinkat(&parent_fd, leaf, AtFlags::empty())
                .map_err(|err| map_errno("unlink file", err))
        }

        fn metadata(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<EntryMeta, FsError> {
            let (parent_fd, leaf) = open_parent_dir(root, rel, false)?;
            let st = statat(&parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|err| map_errno("stat entry", err))?;
            let kind = match file_type_from_stat(&st) {
                FileType::RegularFile => EntryKind::Regular,
                FileType::Symlink => EntryKind::Symlink {
                    target: read_link_from_dir(&parent_fd, leaf)?,
                },
                _ => {
                    return Err(FsError::Io {
                        context: "metadata: entry is not a regular file or symlink".to_owned(),
                    });
                }
            };
            Ok(EntryMeta {
                size: stat_size(&st),
                mode: stat_mode(&st),
                mtime_unix: stat_mtime(&st),
                kind,
                digest: None,
            })
        }

        fn ensure_private_dir(
            &self,
            root: &VerifiedRoot,
            rel: Option<&CanonicalRelPath>,
        ) -> Result<(), FsError> {
            let _dir_fd = open_target_dir(root, rel, true, true)?;
            Ok(())
        }

        fn try_lock_exclusive(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<LockGuard, FsError> {
            let (parent_fd, leaf) = open_parent_dir(root, rel, true)?;
            let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file_fd = openat(
                &parent_fd,
                leaf,
                flags,
                Mode::from_raw_mode(PRIVATE_FILE_MODE),
            )
            .map_err(|err| map_errno("open lock file", err))?;
            let file = File::from(file_fd);
            match file.try_lock() {
                Ok(()) => Ok(LockGuard::new(move || {
                    let _ = file.unlock();
                    drop(file);
                })),
                Err(TryLockError::WouldBlock) => Err(FsError::WouldBlock),
                Err(TryLockError::Error(err)) => Err(super::map_io_error("lock file", &err)),
            }
        }

        fn create_symlink_relative(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
            target: &str,
        ) -> Result<(), FsError> {
            validate_relative_symlink_target(rel, target)?;
            let (parent_fd, leaf) = open_parent_dir(root, rel, true)?;
            symlinkat(target, &parent_fd, leaf).map_err(|err| map_errno("create symlink", err))
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::fs::{File, OpenOptions, TryLockError};
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use bak_core::error::FsError;
    use bak_core::ports::{DirEntry, LockGuard, SafeFs};
    use bak_core::types::{CanonicalRelPath, EntryKind, EntryMeta, VerifiedRoot};
    use tempfile::NamedTempFile;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION};
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetFileSecurityW, GetSecurityDescriptorDacl,
        PSECURITY_DESCRIPTOR,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        REPLACEFILE_WRITE_THROUGH, ReplaceFileW,
    };

    use super::{OsFs, map_io_error, validate_relative_symlink_target};

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    const REPLACE_RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 160];

    fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    fn to_wide_nul(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn resolve_checked_path(
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        create_parents: bool,
    ) -> Result<PathBuf, FsError> {
        let mut cursor = PathBuf::from(root.as_str());
        let root_meta =
            std::fs::symlink_metadata(&cursor).map_err(|err| map_io_error("stat root", &err))?;
        if is_reparse_point(&root_meta) || !root_meta.is_dir() {
            return Err(FsError::SymlinkRefused);
        }

        let segments: Vec<&str> = rel.as_str().split('/').collect();
        let last_idx = segments.len().saturating_sub(1);
        for (idx, segment) in segments.into_iter().enumerate() {
            cursor.push(segment);
            if idx < last_idx {
                match std::fs::symlink_metadata(&cursor) {
                    Ok(meta) => {
                        if is_reparse_point(&meta) {
                            return Err(FsError::SymlinkRefused);
                        }
                        if !meta.is_dir() {
                            return Err(FsError::Io {
                                context: "resolve parent: segment is not a directory".to_owned(),
                            });
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound && create_parents => {
                        std::fs::create_dir(&cursor)
                            .map_err(|create_err| map_io_error("create parent dir", &create_err))?;
                    }
                    Err(err) => return Err(map_io_error("stat parent segment", &err)),
                }
            }
        }
        Ok(cursor)
    }

    fn mtime_unix(meta: &std::fs::Metadata) -> i64 {
        meta.modified()
            .ok()
            .and_then(|ts| match ts.duration_since(UNIX_EPOCH) {
                Ok(dur) => i64::try_from(dur.as_secs()).ok(),
                Err(err) => i64::try_from(err.duration().as_secs())
                    .ok()
                    .map(|secs| -secs),
            })
            .unwrap_or(0)
    }

    fn replace_file_with_retry(target: &Path, replacement: &Path) -> Result<(), FsError> {
        let target_w = to_wide_nul(target);
        let replacement_w = to_wide_nul(replacement);

        for attempt in 0..=REPLACE_RETRY_DELAYS_MS.len() {
            // SAFETY: both UTF-16 buffers are NUL-terminated and live for the entire FFI call;
            // backup, exclude, and reserved pointers are explicitly null per Win32 docs.
            #[expect(
                unsafe_code,
                reason = "Windows atomic replacement with sharing-violation retry requires ReplaceFileW"
            )]
            let ok = unsafe {
                ReplaceFileW(
                    target_w.as_ptr(),
                    replacement_w.as_ptr(),
                    std::ptr::null(),
                    REPLACEFILE_WRITE_THROUGH,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if ok != 0 {
                return Ok(());
            }

            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or_default();
            if raw == i32::try_from(ERROR_SHARING_VIOLATION).unwrap_or(32)
                && let Some(&delay_ms) = REPLACE_RETRY_DELAYS_MS.get(attempt)
            {
                std::thread::sleep(Duration::from_millis(delay_ms));
                continue;
            }
            if raw == i32::try_from(ERROR_FILE_NOT_FOUND).unwrap_or(2) {
                return Err(FsError::NotFound);
            }
            return Err(map_io_error("replace file", &err));
        }
        Err(FsError::Io {
            context: "replace file: sharing violation retries exhausted".to_owned(),
        })
    }

    /// Best-effort DACL presence check on Windows.
    ///
    /// Full SID-only protected-DACL enforcement requires `Win32_System_Threading`
    /// (`OpenProcessToken`) and live Windows CI verification; this check only
    /// confirms the directory carries an explicit DACL rather than a NULL DACL.
    fn verify_dacl_present(dir: &Path) -> Result<(), FsError> {
        let path_w = to_wide_nul(dir);
        let mut needed: u32 = 0;

        // SAFETY: querying required buffer size with a null output pointer is documented
        // by GetFileSecurityW; `path_w` is NUL-terminated and outlives the call.
        #[expect(
            unsafe_code,
            reason = "reading directory DACL presence requires GetFileSecurityW"
        )]
        unsafe {
            GetFileSecurityW(
                path_w.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 {
            return Err(FsError::PermissionDenied);
        }

        let mut buf = vec![0u8; usize::try_from(needed).unwrap_or(0)];
        let mut out_len: u32 = 0;

        // SAFETY: `buf` is allocated with `needed` bytes and remains valid for the call
        // and subsequent GetSecurityDescriptorDacl inspection.
        #[expect(
            unsafe_code,
            reason = "inspecting directory DACL presence requires GetFileSecurityW/GetSecurityDescriptorDacl"
        )]
        let (ok, dacl_present, dacl_ptr) = unsafe {
            let sd: PSECURITY_DESCRIPTOR = buf.as_mut_ptr().cast();
            let fetched = GetFileSecurityW(
                path_w.as_ptr(),
                DACL_SECURITY_INFORMATION,
                sd,
                needed,
                &mut out_len,
            );
            if fetched == 0 {
                (0, 0, std::ptr::null_mut())
            } else {
                let mut present = 0;
                let mut defaulted = 0;
                let mut dacl = std::ptr::null_mut();
                let parsed = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
                (parsed, present, dacl)
            }
        };

        if ok == 0 {
            return Err(FsError::PermissionDenied);
        }
        if dacl_present == 0 || dacl_ptr.is_null() {
            return Err(FsError::PermissionDenied);
        }
        Ok(())
    }

    impl SafeFs for OsFs {
        fn read_file(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<Vec<u8>, FsError> {
            let target = resolve_checked_path(root, rel, false)?;
            let meta = std::fs::symlink_metadata(&target)
                .map_err(|err| map_io_error("stat file", &err))?;
            if is_reparse_point(&meta) {
                return Err(FsError::SymlinkRefused);
            }
            if !meta.is_file() {
                return Err(FsError::Io {
                    context: "read file: entry is not a regular file".to_owned(),
                });
            }
            let mut file = OpenOptions::new()
                .read(true)
                .share_mode(SHARE_ALL)
                .open(&target)
                .map_err(|err| map_io_error("open file for read", &err))?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|err| map_io_error("read file", &err))?;
            Ok(buf)
        }

        fn write_atomic(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
            data: &[u8],
            _mode: u32,
        ) -> Result<(), FsError> {
            let target = resolve_checked_path(root, rel, true)?;
            let Some(parent) = target.parent() else {
                return Err(FsError::Io {
                    context: "write atomic: missing parent directory".to_owned(),
                });
            };
            let existing_meta = std::fs::symlink_metadata(&target).ok();
            if existing_meta.as_ref().is_some_and(is_reparse_point) {
                return Err(FsError::SymlinkRefused);
            }

            let mut tmp = NamedTempFile::new_in(parent)
                .map_err(|err| map_io_error("create temp file", &err))?;
            tmp.as_file_mut()
                .write_all(data)
                .map_err(|err| map_io_error("write temp file", &err))?;
            tmp.as_file()
                .sync_all()
                .map_err(|err| map_io_error("sync temp file", &err))?;

            if existing_meta.is_some() {
                let tmp_path = tmp.into_temp_path();
                match replace_file_with_retry(&target, &tmp_path) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        Ok(())
                    }
                    Err(FsError::NotFound) => tmp_path
                        .persist(&target)
                        .map(|_| ())
                        .map_err(|err| map_io_error("persist temp file", &err.error)),
                    Err(err) => Err(err),
                }
            } else {
                tmp.persist(&target)
                    .map(|_| ())
                    .map_err(|err| map_io_error("persist temp file", &err.error))
            }
        }

        fn read_link(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<String, FsError> {
            let target = resolve_checked_path(root, rel, false)?;
            let raw = std::fs::read_link(&target).map_err(|err| map_io_error("read link", &err))?;
            raw.to_str().map(str::to_owned).ok_or_else(|| FsError::Io {
                context: "read link: target is not valid utf-8".to_owned(),
            })
        }

        fn list_dir(
            &self,
            root: &VerifiedRoot,
            rel: Option<&CanonicalRelPath>,
        ) -> Result<Vec<DirEntry>, FsError> {
            let dir_path = match rel {
                Some(path) => resolve_checked_path(root, path, false)?,
                None => PathBuf::from(root.as_str()),
            };
            let dir_meta = std::fs::symlink_metadata(&dir_path)
                .map_err(|err| map_io_error("stat directory", &err))?;
            if is_reparse_point(&dir_meta) || !dir_meta.is_dir() {
                return Err(FsError::SymlinkRefused);
            }
            let mut entries = Vec::new();
            for item in
                std::fs::read_dir(&dir_path).map_err(|err| map_io_error("read directory", &err))?
            {
                let entry = item.map_err(|err| map_io_error("iterate directory", &err))?;
                let name = entry
                    .file_name()
                    .to_str()
                    .ok_or_else(|| FsError::Io {
                        context: "list dir: entry name is not valid utf-8".to_owned(),
                    })?
                    .to_owned();
                let meta = std::fs::symlink_metadata(entry.path())
                    .map_err(|err| map_io_error("stat directory entry", &err))?;
                let is_symlink = is_reparse_point(&meta) || meta.file_type().is_symlink();
                entries.push(DirEntry {
                    name,
                    is_dir: !is_symlink && meta.is_dir(),
                    is_symlink,
                    size: meta.len(),
                    mode: if is_symlink {
                        0o777
                    } else if meta.is_dir() {
                        0o700
                    } else {
                        0o600
                    },
                    mtime_unix: mtime_unix(&meta),
                });
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        }

        fn remove_file(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<(), FsError> {
            let target = resolve_checked_path(root, rel, false)?;
            let meta = std::fs::symlink_metadata(&target)
                .map_err(|err| map_io_error("stat file for removal", &err))?;
            if meta.is_dir() && !is_reparse_point(&meta) {
                return Err(FsError::Io {
                    context: "remove file: entry is a directory".to_owned(),
                });
            }
            std::fs::remove_file(&target).map_err(|err| map_io_error("remove file", &err))
        }

        fn metadata(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<EntryMeta, FsError> {
            let target = resolve_checked_path(root, rel, false)?;
            let meta = std::fs::symlink_metadata(&target)
                .map_err(|err| map_io_error("stat entry", &err))?;
            let kind = if is_reparse_point(&meta) || meta.file_type().is_symlink() {
                if meta.file_type().is_symlink() {
                    let link_target = std::fs::read_link(&target)
                        .map_err(|err| map_io_error("read link", &err))?;
                    let utf8 = link_target.to_str().ok_or_else(|| FsError::Io {
                        context: "read link: target is not valid utf-8".to_owned(),
                    })?;
                    EntryKind::Symlink {
                        target: utf8.to_owned(),
                    }
                } else {
                    return Err(FsError::SymlinkRefused);
                }
            } else if meta.is_file() {
                EntryKind::Regular
            } else {
                return Err(FsError::Io {
                    context: "metadata: entry is not a regular file or symlink".to_owned(),
                });
            };
            Ok(EntryMeta {
                size: meta.len(),
                mode: if matches!(kind, EntryKind::Symlink { .. }) {
                    0o777
                } else {
                    0o600
                },
                mtime_unix: mtime_unix(&meta),
                kind,
                digest: None,
            })
        }

        fn ensure_private_dir(
            &self,
            root: &VerifiedRoot,
            rel: Option<&CanonicalRelPath>,
        ) -> Result<(), FsError> {
            let dir_path = match rel {
                Some(path) => {
                    let target = resolve_checked_path(root, path, true)?;
                    match std::fs::symlink_metadata(&target) {
                        Ok(meta) if is_reparse_point(&meta) => return Err(FsError::SymlinkRefused),
                        Ok(meta) if !meta.is_dir() => {
                            return Err(FsError::Io {
                                context: "ensure private dir: entry is not a directory".to_owned(),
                            });
                        }
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            std::fs::create_dir(&target)
                                .map_err(|c_err| map_io_error("create private dir", &c_err))?;
                        }
                        Err(err) => return Err(map_io_error("stat private dir", &err)),
                    }
                    target
                }
                None => PathBuf::from(root.as_str()),
            };
            verify_dacl_present(&dir_path)
        }

        fn try_lock_exclusive(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
        ) -> Result<LockGuard, FsError> {
            let target = resolve_checked_path(root, rel, true)?;
            if let Ok(meta) = std::fs::symlink_metadata(&target)
                && is_reparse_point(&meta)
            {
                return Err(FsError::SymlinkRefused);
            }
            let file: File = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(SHARE_ALL)
                .open(&target)
                .map_err(|err| map_io_error("open lock file", &err))?;
            match file.try_lock() {
                Ok(()) => Ok(LockGuard::new(move || {
                    let _ = file.unlock();
                    drop(file);
                })),
                Err(TryLockError::WouldBlock) => Err(FsError::WouldBlock),
                Err(TryLockError::Error(err)) => Err(map_io_error("lock file", &err)),
            }
        }

        fn create_symlink_relative(
            &self,
            _root: &VerifiedRoot,
            rel: &CanonicalRelPath,
            target: &str,
        ) -> Result<(), FsError> {
            validate_relative_symlink_target(rel, target)?;
            Err(FsError::Unsupported)
        }
    }

    #[expect(
        dead_code,
        reason = "kept for parity if future tests inspect clock type"
    )]
    fn _assert_system_time_send(_t: SystemTime) {}
}
