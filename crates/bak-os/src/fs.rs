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
//! directories, private directories are hardened and verified with a protected
//! user-SID-only DACL (`SE_DACL_PROTECTED` with no inherited or broad ACEs),
//! atomic overwrites retry `ReplaceFileW` with bounded backoff on
//! `ERROR_SHARING_VIOLATION`, and `create_symlink_relative` returns
//! [`FsError::Unsupported`].

use std::path::Path;

use bak_core::error::FsError;
use bak_core::ports::SafeFs;
use bak_core::types::{CanonicalRelPath, VerifiedRoot};

/// Classification of a directory's Windows discretionary ACL (DACL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsAclStatus {
    /// The DACL has `SE_DACL_PROTECTED` set, is non-empty, contains only
    /// non-inherited `ACCESS_ALLOWED_ACE` entries for the current process user
    /// SID, and includes at least one effective non-zero allow ACE on the
    /// directory itself.
    ProtectedUserSidOnly,
    /// The DACL lacks `SE_DACL_PROTECTED`, is empty, includes inherited ACEs,
    /// contains non-allow ACEs (such as deny or audit ACEs), or grants access
    /// to any SID other than the current process user SID.
    UnprotectedOrBroad,
    /// The directory carries no DACL (NULL DACL) or `SE_DACL_PRESENT` is clear.
    MissingDacl,
    /// The current platform does not use Windows DACLs.
    Unsupported,
}

/// Inspects `path`'s Windows DACL without following symlinks or reparse points.
///
/// On non-Windows platforms this always returns
/// `Ok(WindowsAclStatus::Unsupported)`.
///
/// # Errors
///
/// On Windows, returns [`FsError::NotFound`] if `path` does not exist,
/// [`FsError::SymlinkRefused`] if `path` is a reparse point,
/// [`FsError::PermissionDenied`] if querying the process token or security
/// descriptor is denied or malformed, or [`FsError::Io`] if `path` is not a
/// directory or another OS error occurs.
pub fn inspect_private_dir_acl(path: &Path) -> Result<WindowsAclStatus, FsError> {
    #[cfg(windows)]
    {
        imp::inspect_private_dir_acl(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(WindowsAclStatus::Unsupported)
    }
}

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

impl OsFs {
    /// Reads a regular file without dereferencing symlinks, enforcing `max_bytes`
    /// during the read itself so concurrent growth cannot exceed the cap.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::NotFound`] if missing, [`FsError::SymlinkRefused`] if
    /// symlink/reparse point, or [`FsError::Io`] if non-regular or exceeding `max_bytes`.
    pub fn read_file_bounded(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        max_bytes: u64,
    ) -> Result<Vec<u8>, FsError> {
        imp::read_file_bounded(root, rel, max_bytes)
    }

    /// Atomically publishes `src_rel` to `dest_rel` within `root` without
    /// overwriting an existing file or symlink (`linkat` / `hard_link`).
    ///
    /// Returns `Ok(true)` when published, or `Ok(false)` when `dest_rel`
    /// already exists (including a dangling symlink).
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if parent traversal fails, `src_rel` is missing or
    /// a symlink/reparse point, or the OS link call fails.
    pub fn publish_no_clobber(
        &self,
        root: &VerifiedRoot,
        src_rel: &CanonicalRelPath,
        dest_rel: &CanonicalRelPath,
    ) -> Result<bool, FsError> {
        imp::publish_no_clobber(root, src_rel, dest_rel)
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
        AtFlags, Dir, FileType, Mode, OFlags, Stat, fchmod, fstat, fsync, linkat, mkdirat, openat,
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
                match mkdirat(dir_fd, segment, mode_from_u32(dir_mode)) {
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
                fchmod(&created, mode_from_u32(dir_mode))
                    .map_err(|err| map_errno("chmod created directory", err))?;
                return Ok(created);
            }
            Err(Errno::NOTDIR) if is_symlink_entry(dir_fd, segment) => {
                return Err(FsError::SymlinkRefused);
            }
            Err(err) => return Err(map_errno("open directory segment", err)),
        };

        if enforce_mode {
            fchmod(&child_fd, mode_from_u32(dir_mode))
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
                fchmod(&dir_fd, mode_from_u32(PRIVATE_DIR_MODE))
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
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            fsync(file).map_err(|err| map_errno("fsync temp file", err))
        }
    }

    fn mode_from_u32(mode: u32) -> Mode {
        // Permission bits masked to 0o777 always fit in RawMode (u16 on macOS/BSD, u32 on Linux).
        let raw = rustix::fs::RawMode::try_from(mode & 0o777).unwrap_or(0o600);
        Mode::from_raw_mode(raw)
    }

    fn file_type_from_stat(st: &Stat) -> FileType {
        FileType::from_raw_mode(st.st_mode)
    }

    fn stat_mode(st: &Stat) -> u32 {
        #[cfg_attr(
            target_os = "linux",
            expect(
                clippy::useless_conversion,
                reason = "st_mode is u16 on macOS/BSD and u32 on Linux"
            )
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

    fn write_atomic_inner(
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        data: &[u8],
        mode: u32,
        sync: bool,
    ) -> Result<(), FsError> {
        let (parent_fd, leaf) = open_parent_dir(root, rel, true)?;
        let (tmp_fd, tmp_name) = create_private_temp(&parent_fd, leaf)?;
        let mut guard = TempEntryGuard {
            parent_fd: &parent_fd,
            name: tmp_name,
            armed: true,
        };

        // Enforce private 0600 mode before writing any bytes, regardless of umask.
        fchmod(&tmp_fd, mode_from_u32(PRIVATE_FILE_MODE))
            .map_err(|err| map_errno("chmod temp file private", err))?;

        let mut tmp_file = File::from(tmp_fd);
        tmp_file
            .write_all(data)
            .map_err(|err| super::map_io_error("write temp file", &err))?;

        let target_mode = mode & 0o777;
        if target_mode != PRIVATE_FILE_MODE {
            fchmod(&tmp_file, mode_from_u32(target_mode))
                .map_err(|err| map_errno("chmod temp file target mode", err))?;
        }

        if sync {
            sync_file_durable(&tmp_file)?;
        }
        drop(tmp_file);

        renameat(&parent_fd, guard.name.as_str(), &parent_fd, leaf)
            .map_err(|err| map_errno("rename temp file", err))?;
        guard.armed = false;

        if sync {
            fsync(&parent_fd).map_err(|err| map_errno("fsync parent directory", err))?;
        }
        Ok(())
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
                mode_from_u32(PRIVATE_FILE_MODE),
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

    pub(super) fn read_file_bounded(
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        max_bytes: u64,
    ) -> Result<Vec<u8>, FsError> {
        let (parent_fd, leaf) = open_parent_dir(root, rel, false)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file_fd = openat(&parent_fd, leaf, flags, Mode::empty())
            .map_err(|err| map_errno("open file for bounded read", err))?;
        let st = fstat(&file_fd).map_err(|err| map_errno("stat open file", err))?;
        if file_type_from_stat(&st) != FileType::RegularFile {
            return Err(FsError::Io {
                context: "read file bounded: entry is not a regular file".to_owned(),
            });
        }
        let file = File::from(file_fd);
        let mut buf = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|err| super::map_io_error("read file bounded", &err))?;
        if buf.len() as u64 > max_bytes {
            return Err(FsError::Io {
                context: "read file bounded: entry exceeds byte cap".to_owned(),
            });
        }
        Ok(buf)
    }

    pub(super) fn publish_no_clobber(
        root: &VerifiedRoot,
        src_rel: &CanonicalRelPath,
        dest_rel: &CanonicalRelPath,
    ) -> Result<bool, FsError> {
        let (src_parent, src_leaf) = open_parent_dir(root, src_rel, false)?;
        let (dst_parent, dst_leaf) = open_parent_dir(root, dest_rel, false)?;
        match linkat(
            &src_parent,
            src_leaf,
            &dst_parent,
            dst_leaf,
            AtFlags::empty(),
        ) {
            Ok(()) => {
                fsync(&dst_parent).map_err(|err| map_errno("fsync parent directory", err))?;
                Ok(true)
            }
            Err(Errno::EXIST) => Ok(false),
            Err(err) => Err(map_errno("publish no clobber", err)),
        }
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
            write_atomic_inner(root, rel, data, mode, true)
        }

        fn write_atomic_deferred(
            &self,
            root: &VerifiedRoot,
            rel: &CanonicalRelPath,
            data: &[u8],
            mode: u32,
        ) -> Result<(), FsError> {
            // On Linux, skips per-file fsync so callers can batch durability with
            // `sync_root` (`syncfs`) before committing manifests. A crash before
            // `sync_root` can leave an unreferenced torn/0-byte blob, which
            // `FlatCasStore::put_blob_inner` verifies and repairs before deduplicating.
            #[cfg(target_os = "linux")]
            {
                write_atomic_inner(root, rel, data, mode, false)
            }
            #[cfg(not(target_os = "linux"))]
            {
                write_atomic_inner(root, rel, data, mode, true)
            }
        }

        fn sync_root(&self, root: &VerifiedRoot) -> Result<(), FsError> {
            #[cfg(target_os = "linux")]
            {
                let root_fd = open_root_fd(root)?;
                rustix::fs::syncfs(&root_fd).map_err(|err| map_errno("syncfs store root", err))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = root;
                Ok(())
            }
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
            let file_fd = openat(&parent_fd, leaf, flags, mode_from_u32(PRIVATE_FILE_MODE))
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
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use bak_core::error::FsError;
    use bak_core::ports::{DirEntry, LockGuard, SafeFs};
    use bak_core::types::{CanonicalRelPath, EntryKind, EntryMeta, VerifiedRoot};
    use tempfile::NamedTempFile;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
        ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, ACL_SIZE_INFORMATION,
        AclSizeInformation, AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetLengthSid,
        GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation,
        InitializeAcl, IsValidAcl, IsValidSid, OBJECT_INHERIT_ACE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
        SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, REPLACEFILE_WRITE_THROUGH, ReplaceFileW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::{OsFs, WindowsAclStatus, map_io_error, validate_relative_symlink_target};

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    const REPLACE_RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 160];
    const ACCESS_ALLOWED_ACE_TYPE_U8: u8 = 0;
    const INHERITED_ACE_U8: u8 = 0x10;
    const INHERIT_ONLY_ACE_U8: u8 = 0x08;
    const MIN_SID_BYTES: usize = 8;

    /// RAII guard for owned Win32 kernel/security handles (closed via `CloseHandle`).
    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned non-null handle returned by OpenProcessToken
                // and is closed once when this guard is dropped.
                #[expect(
                    unsafe_code,
                    reason = "closing an owned Win32 token handle requires CloseHandle"
                )]
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII guard for buffers allocated by Win32 security APIs (freed via `LocalFree`).
    struct LocalAllocGuard(HLOCAL);

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned non-null pointer allocated by
                // GetNamedSecurityInfoW and freed once with LocalFree on drop.
                #[expect(
                    unsafe_code,
                    reason = "freeing Win32-allocated security descriptors requires LocalFree"
                )]
                unsafe {
                    let _ = LocalFree(self.0);
                }
            }
        }
    }

    /// Owned, 8-byte-aligned copy of a validated Win32 SID.
    struct OwnedSid {
        words: Vec<u64>,
        len: u32,
    }

    impl OwnedSid {
        fn as_psid(&mut self) -> PSID {
            self.words.as_mut_ptr().cast()
        }
    }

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

    fn map_win32_error(op: &str, code: u32) -> FsError {
        match code {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => FsError::NotFound,
            ERROR_ACCESS_DENIED => FsError::PermissionDenied,
            _ => FsError::Io {
                context: format!("{op}: win32 error {code}"),
            },
        }
    }

    fn check_dir_not_reparse(path: &Path, op: &str) -> Result<(), FsError> {
        let meta = std::fs::symlink_metadata(path).map_err(|err| map_io_error(op, &err))?;
        if is_reparse_point(&meta) {
            return Err(FsError::SymlinkRefused);
        }
        if !meta.is_dir() {
            return Err(FsError::Io {
                context: format!("{op}: path is not a directory"),
            });
        }
        Ok(())
    }

    fn copy_sid_from_token_user(buf: &[u64], written_usize: usize) -> Result<OwnedSid, FsError> {
        let word_size = std::mem::size_of::<u64>();
        // SAFETY: `buf` holds at least `size_of::<TOKEN_USER>()` initialized bytes
        // populated by GetTokenInformation(TokenUser).
        #[expect(
            unsafe_code,
            reason = "decoding TOKEN_USER returned by GetTokenInformation requires unaligned read"
        )]
        let token_user = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_USER>()) };
        let sid_ptr = token_user.User.Sid;
        if sid_ptr.is_null() {
            return Err(FsError::PermissionDenied);
        }

        // SAFETY: `sid_ptr` is non-null and points into `buf` returned by TokenUser.
        #[expect(
            unsafe_code,
            reason = "validating and measuring the Win32 SID requires IsValidSid/GetLengthSid"
        )]
        let (sid_valid, sid_len) = unsafe {
            let valid = IsValidSid(sid_ptr) != 0;
            let len = if valid { GetLengthSid(sid_ptr) } else { 0 };
            (valid, len)
        };
        let sid_len_usize = usize::try_from(sid_len).map_err(|_| FsError::PermissionDenied)?;
        let max_sid = usize::try_from(SECURITY_MAX_SID_SIZE).unwrap_or(68);
        if !sid_valid || !(MIN_SID_BYTES..=max_sid).contains(&sid_len_usize) {
            return Err(FsError::PermissionDenied);
        }

        let buf_start = buf.as_ptr().addr();
        let buf_end = buf_start
            .checked_add(written_usize)
            .ok_or(FsError::PermissionDenied)?;
        let sid_start = sid_ptr.addr();
        let sid_end = sid_start
            .checked_add(sid_len_usize)
            .ok_or(FsError::PermissionDenied)?;
        if sid_start < buf_start || sid_end > buf_end {
            return Err(FsError::PermissionDenied);
        }

        let mut words = vec![0u64; sid_len_usize.div_ceil(word_size)];
        // SAFETY: `sid_ptr` is a validated SID fully contained inside `buf[..written_usize]`
        // and `words` is a disjoint allocation with at least `sid_len_usize` writable bytes.
        #[expect(
            unsafe_code,
            reason = "copying validated Win32 SID bytes into an owned aligned buffer"
        )]
        unsafe {
            std::ptr::copy_nonoverlapping(
                sid_ptr.cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                sid_len_usize,
            );
        }
        Ok(OwnedSid {
            words,
            len: sid_len,
        })
    }

    fn current_process_user_sid() -> Result<OwnedSid, FsError> {
        let mut raw_token: HANDLE = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed,
        // and `raw_token` is a valid out-pointer initialized on success.
        #[expect(
            unsafe_code,
            reason = "reading current process user SID requires OpenProcessToken"
        )]
        let opened =
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut raw_token) };
        if opened == 0 || raw_token.is_null() {
            return Err(FsError::PermissionDenied);
        }
        let token = OwnedHandle(raw_token);

        let mut needed: u32 = 0;
        // SAFETY: probing required buffer size with a null pointer and length 0 is
        // documented by GetTokenInformation; `token.0` is an open TOKEN_QUERY handle.
        #[expect(
            unsafe_code,
            reason = "sizing TokenUser buffer requires GetTokenInformation"
        )]
        let probe_ok = unsafe {
            GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &raw mut needed)
        };
        let probe_err = std::io::Error::last_os_error()
            .raw_os_error()
            .and_then(|raw| u32::try_from(raw).ok());
        if probe_ok != 0 || probe_err != Some(ERROR_INSUFFICIENT_BUFFER) {
            return Err(FsError::PermissionDenied);
        }

        let needed_usize = usize::try_from(needed).map_err(|_| FsError::PermissionDenied)?;
        let min_token_user = std::mem::size_of::<TOKEN_USER>();
        if needed_usize < min_token_user {
            return Err(FsError::PermissionDenied);
        }

        let word_size = std::mem::size_of::<u64>();
        let mut buf = vec![0u64; needed_usize.div_ceil(word_size)];
        let buf_bytes = buf
            .len()
            .checked_mul(word_size)
            .ok_or(FsError::PermissionDenied)?;
        let buf_len_u32 = u32::try_from(buf_bytes).map_err(|_| FsError::PermissionDenied)?;
        let mut written: u32 = 0;

        // SAFETY: `buf` is 8-byte aligned (satisfying TOKEN_USER alignment), contains
        // `buf_len_u32` writable bytes, and outlives the call and subsequent SID copy.
        #[expect(
            unsafe_code,
            reason = "fetching current process TokenUser requires GetTokenInformation"
        )]
        let fetched = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast(),
                buf_len_u32,
                &raw mut written,
            )
        };
        let written_usize = usize::try_from(written).map_err(|_| FsError::PermissionDenied)?;
        if fetched == 0 || written_usize < min_token_user || written_usize > buf_bytes {
            return Err(FsError::PermissionDenied);
        }

        copy_sid_from_token_user(&buf, written_usize)
    }

    fn harden_private_dir_dacl(dir: &Path, user_sid: &mut OwnedSid) -> Result<(), FsError> {
        let sid_len_usize = usize::try_from(user_sid.len).map_err(|_| FsError::PermissionDenied)?;
        let min_acl_len = std::mem::size_of::<ACL>()
            .checked_add(std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart))
            .and_then(|n| n.checked_add(sid_len_usize))
            .ok_or(FsError::PermissionDenied)?;
        let word_size = std::mem::size_of::<u64>();
        let acl_words = min_acl_len.div_ceil(word_size);
        let acl_bytes = acl_words
            .checked_mul(word_size)
            .ok_or(FsError::PermissionDenied)?;
        if acl_bytes > usize::from(u16::MAX) {
            return Err(FsError::PermissionDenied);
        }
        let acl_len_u32 = u32::try_from(acl_bytes).map_err(|_| FsError::PermissionDenied)?;
        let mut acl_buf = vec![0u64; acl_words];
        let path_w = to_wide_nul(dir);

        // SAFETY: `acl_buf` is 8-byte aligned (exceeding Win32's 4-byte ACL alignment
        // requirement) and sized for one ACCESS_ALLOWED_ACE containing `user_sid`;
        // `user_sid` holds a validated owned SID; `path_w` is NUL-terminated.
        #[expect(
            unsafe_code,
            reason = "setting a protected user-SID-only DACL requires Win32 ACL APIs"
        )]
        let status = unsafe {
            let acl_ptr: *mut ACL = acl_buf.as_mut_ptr().cast();
            if InitializeAcl(acl_ptr, acl_len_u32, ACL_REVISION) == 0 {
                return Err(FsError::PermissionDenied);
            }
            let ace_flags = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
            if AddAccessAllowedAceEx(
                acl_ptr,
                ACL_REVISION,
                ace_flags,
                FILE_ALL_ACCESS,
                user_sid.as_psid(),
            ) == 0
            {
                return Err(FsError::PermissionDenied);
            }
            SetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl_ptr,
                std::ptr::null(),
            )
        };

        if status != ERROR_SUCCESS {
            return Err(map_win32_error("harden private dir dacl", status));
        }
        Ok(())
    }

    enum AceVerdict {
        EffectiveUserAllow,
        InheritOnlyUserAllow,
        BroadOrUnexpected,
    }

    /// # Safety
    ///
    /// `ace_ptr` must be a valid non-null pointer returned by `GetAce` on a
    /// validated live ACL, and `user_psid` must point to a valid Win32 SID.
    #[expect(
        unsafe_code,
        reason = "inspecting raw Win32 ACE headers, masks, and SIDs requires unsafe pointer access"
    )]
    unsafe fn check_ace_matches_user(
        ace_ptr: *mut core::ffi::c_void,
        user_psid: PSID,
    ) -> Result<AceVerdict, FsError> {
        let mask_offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, Mask);
        let sid_offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        // SAFETY: caller guarantees `ace_ptr` comes from GetAce on a valid ACL.
        let header = unsafe { std::ptr::read_unaligned(ace_ptr.cast::<ACE_HEADER>()) };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE_U8 || header.AceFlags & INHERITED_ACE_U8 != 0 {
            return Ok(AceVerdict::BroadOrUnexpected);
        }

        let ace_size = usize::from(header.AceSize);
        let min_ace_size = sid_offset
            .checked_add(MIN_SID_BYTES)
            .ok_or(FsError::PermissionDenied)?;
        if ace_size < min_ace_size {
            return Err(FsError::PermissionDenied);
        }

        // SAFETY: `ace_size >= sid_offset + MIN_SID_BYTES`, so `Mask` (offset 4, 4 bytes)
        // and the SID header (offset 8, >= 8 bytes) lie within this ACE. `EqualSid` is
        // called only after confirming the full SID length fits within `ace_size`.
        let (mask, sid_in_bounds, matches_user) = unsafe {
            let ace_bytes = ace_ptr.cast::<u8>();
            let ace_mask = std::ptr::read_unaligned(ace_bytes.add(mask_offset).cast::<u32>());
            let ace_sid: PSID = ace_bytes.add(sid_offset).cast();
            if IsValidSid(ace_sid) == 0 {
                (ace_mask, false, false)
            } else {
                let len_usize = usize::try_from(GetLengthSid(ace_sid)).unwrap_or(usize::MAX);
                let in_bounds = len_usize >= MIN_SID_BYTES
                    && sid_offset
                        .checked_add(len_usize)
                        .is_some_and(|end| end <= ace_size);
                let equal = in_bounds && EqualSid(ace_sid, user_psid) != 0;
                (ace_mask, in_bounds, equal)
            }
        };

        if !sid_in_bounds {
            return Err(FsError::PermissionDenied);
        }
        if !matches_user {
            return Ok(AceVerdict::BroadOrUnexpected);
        }
        if header.AceFlags & INHERIT_ONLY_ACE_U8 == 0 && mask != 0 {
            Ok(AceVerdict::EffectiveUserAllow)
        } else {
            Ok(AceVerdict::InheritOnlyUserAllow)
        }
    }

    /// # Safety
    ///
    /// `dacl` must be a non-null ACL pointer referencing a live security
    /// descriptor owned by the caller for the duration of this call.
    #[expect(
        unsafe_code,
        reason = "validating and walking a Win32 DACL requires IsValidAcl/GetAclInformation/GetAce"
    )]
    unsafe fn validate_dacl_aces(
        dacl: *mut ACL,
        user_sid: &mut OwnedSid,
    ) -> Result<WindowsAclStatus, FsError> {
        let size_info_len = u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>())
            .map_err(|_| FsError::PermissionDenied)?;
        let mut size_info = ACL_SIZE_INFORMATION::default();

        // SAFETY: caller guarantees `dacl` references a live security descriptor;
        // `size_info` matches `size_info_len`.
        let acl_ok = unsafe {
            IsValidAcl(dacl) != 0
                && GetAclInformation(
                    dacl,
                    (&raw mut size_info).cast(),
                    size_info_len,
                    AclSizeInformation,
                ) != 0
        };
        if !acl_ok {
            return Err(FsError::PermissionDenied);
        }
        if size_info.AceCount == 0 {
            return Ok(WindowsAclStatus::UnprotectedOrBroad);
        }

        let owner_ptr = user_sid.as_psid();
        let mut has_effective_user_ace = false;

        for idx in 0..size_info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: `dacl` passed IsValidAcl and `idx < size_info.AceCount`.
            let got_ace = unsafe { GetAce(dacl, idx, &raw mut ace_ptr) };
            if got_ace == 0 || ace_ptr.is_null() {
                return Err(FsError::PermissionDenied);
            }
            // SAFETY: `ace_ptr` came from GetAce on a valid ACL and `owner_ptr` is valid.
            match unsafe { check_ace_matches_user(ace_ptr, owner_ptr)? } {
                AceVerdict::EffectiveUserAllow => has_effective_user_ace = true,
                AceVerdict::InheritOnlyUserAllow => {}
                AceVerdict::BroadOrUnexpected => return Ok(WindowsAclStatus::UnprotectedOrBroad),
            }
        }

        if has_effective_user_ace {
            Ok(WindowsAclStatus::ProtectedUserSidOnly)
        } else {
            Ok(WindowsAclStatus::UnprotectedOrBroad)
        }
    }

    fn inspect_private_dir_acl_with_sid(
        dir: &Path,
        user_sid: &mut OwnedSid,
    ) -> Result<WindowsAclStatus, FsError> {
        let path_w = to_wide_nul(dir);
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

        // SAFETY: `path_w` is NUL-terminated and outlives the call; optional output
        // pointers are explicitly null; returned `sd` is immediately owned by LocalAllocGuard.
        #[expect(
            unsafe_code,
            reason = "reading a directory security descriptor requires GetNamedSecurityInfoW"
        )]
        let status = unsafe {
            GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut sd,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(map_win32_error("inspect dir acl", status));
        }
        if sd.is_null() {
            return Err(FsError::PermissionDenied);
        }
        let _sd_guard = LocalAllocGuard(sd);

        let mut dacl_present = 0;
        let mut dacl_defaulted = 0;
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut control: u16 = 0;
        let mut revision: u32 = 0;

        // SAFETY: `sd` is a valid security descriptor owned by `_sd_guard` for the
        // entire call and any subsequent `validate_dacl_aces` inspection.
        #[expect(
            unsafe_code,
            reason = "inspecting DACL presence and SE_DACL_PROTECTED requires Win32 SD getters"
        )]
        let parsed = unsafe {
            GetSecurityDescriptorDacl(
                sd,
                &raw mut dacl_present,
                &raw mut dacl,
                &raw mut dacl_defaulted,
            ) != 0
                && GetSecurityDescriptorControl(sd, &raw mut control, &raw mut revision) != 0
        };
        if !parsed {
            return Err(FsError::PermissionDenied);
        }
        if dacl_present == 0 || dacl.is_null() {
            return Ok(WindowsAclStatus::MissingDacl);
        }
        if control & SE_DACL_PROTECTED == 0 {
            return Ok(WindowsAclStatus::UnprotectedOrBroad);
        }

        // SAFETY: `sd` is a valid live security descriptor owned by `_sd_guard`,
        // and `dacl` is a non-null ACL pointer inside `sd` with `dacl_present != 0`.
        #[expect(
            unsafe_code,
            reason = "calling validate_dacl_aces on a live Win32 DACL pointer"
        )]
        unsafe {
            validate_dacl_aces(dacl, user_sid)
        }
    }

    pub(super) fn inspect_private_dir_acl(path: &Path) -> Result<WindowsAclStatus, FsError> {
        check_dir_not_reparse(path, "inspect dir acl")?;
        let mut user_sid = current_process_user_sid()?;
        inspect_private_dir_acl_with_sid(path, &mut user_sid)
    }

    pub(super) fn read_file_bounded(
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        max_bytes: u64,
    ) -> Result<Vec<u8>, FsError> {
        let target = resolve_checked_path(root, rel, false)?;
        let meta =
            std::fs::symlink_metadata(&target).map_err(|err| map_io_error("stat file", &err))?;
        if is_reparse_point(&meta) {
            return Err(FsError::SymlinkRefused);
        }
        if !meta.is_file() {
            return Err(FsError::Io {
                context: "read file bounded: entry is not a regular file".to_owned(),
            });
        }
        let file = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .open(&target)
            .map_err(|err| map_io_error("open file for bounded read", &err))?;
        let mut buf = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|err| map_io_error("read file bounded", &err))?;
        if buf.len() as u64 > max_bytes {
            return Err(FsError::Io {
                context: "read file bounded: entry exceeds byte cap".to_owned(),
            });
        }
        Ok(buf)
    }

    pub(super) fn publish_no_clobber(
        root: &VerifiedRoot,
        src_rel: &CanonicalRelPath,
        dest_rel: &CanonicalRelPath,
    ) -> Result<bool, FsError> {
        let src_path = resolve_checked_path(root, src_rel, false)?;
        let src_meta = std::fs::symlink_metadata(&src_path)
            .map_err(|err| map_io_error("stat staging file", &err))?;
        if is_reparse_point(&src_meta) {
            return Err(FsError::SymlinkRefused);
        }
        let dst_path = resolve_checked_path(root, dest_rel, false)?;
        match std::fs::hard_link(&src_path, &dst_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(map_io_error("publish no clobber", &err)),
        }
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
            let dir_path = if let Some(path) = rel {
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
            } else {
                let root_path = PathBuf::from(root.as_str());
                check_dir_not_reparse(&root_path, "ensure private dir")?;
                root_path
            };
            let mut user_sid = current_process_user_sid()?;
            harden_private_dir_dacl(&dir_path, &mut user_sid)?;
            match inspect_private_dir_acl_with_sid(&dir_path, &mut user_sid)? {
                WindowsAclStatus::ProtectedUserSidOnly => Ok(()),
                WindowsAclStatus::UnprotectedOrBroad
                | WindowsAclStatus::MissingDacl
                | WindowsAclStatus::Unsupported => Err(FsError::PermissionDenied),
            }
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
}
