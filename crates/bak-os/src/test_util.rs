//! Isolated test harnesses gated behind `#[cfg(any(test, feature = "test-util"))]`.
//!
//! Provides:
//! - [`MemoryFs`]: in-memory [`SafeFs`] with fault injection, lock contention,
//!   symlink escape checks, and [`CaseFoldKey`] collision detection.
//! - [`FakeScheduler`]: recording [`Scheduler`] stub that never invokes OS daemons.
//! - [`TestEnv`]: `TempDir`-backed real [`OsFs`] + [`EnvPaths`] fixture with zero
//!   `std::env::set_var` calls.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use bak_core::agents::OsPlatform;
use bak_core::error::{FsError, SchedulerError};
use bak_core::ports::{DirEntry, LockGuard, SafeFs, ScheduleInterval, ScheduleStatus, Scheduler};
use bak_core::types::{
    CanonicalRelPath, CaseFoldKey, EntryKind, EntryMeta, ProfileSlug, VerifiedRoot,
};
use tempfile::TempDir;

use crate::fs::{OsFs, validate_relative_symlink_target};
use crate::paths::EnvPaths;

#[derive(Debug, Clone)]
struct MemoryEntry {
    rel_path: CanonicalRelPath,
    data: Vec<u8>,
    symlink_target: Option<String>,
    mode: u32,
    mtime_unix: i64,
}

#[derive(Debug, Default)]
struct MemoryState {
    dirs: BTreeMap<CaseFoldKey, String>,
    entries: BTreeMap<CaseFoldKey, MemoryEntry>,
    locks: BTreeSet<CaseFoldKey>,
    fail_nth_write: Option<usize>,
    write_count: usize,
    force_lock_busy: bool,
    simulate_unsupported_symlinks: bool,
    reject_case_collisions: bool,
    tick: i64,
}

impl MemoryState {
    fn next_mtime(&mut self) -> i64 {
        self.tick += 1;
        1_700_000_000 + self.tick
    }

    fn ensure_ancestors_no_symlink(
        &self,
        rel: &CanonicalRelPath,
        create_missing: bool,
    ) -> Result<Vec<CaseFoldKey>, FsError> {
        let mut to_create = Vec::new();
        let mut acc = String::new();
        let segments: Vec<&str> = rel.as_str().split('/').collect();
        let parent_count = segments.len().saturating_sub(1);

        for segment in segments.into_iter().take(parent_count) {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(segment);
            let parsed = CanonicalRelPath::parse(&acc).map_err(|_| FsError::Io {
                context: "memory fs: invalid parent segment".to_owned(),
            })?;
            let key = parsed.case_fold_key();
            if let Some(existing) = self.entries.get(&key) {
                if existing.symlink_target.is_some() {
                    return Err(FsError::SymlinkRefused);
                }
                return Err(FsError::Io {
                    context: "memory fs: parent segment is a regular file".to_owned(),
                });
            }
            if !self.dirs.contains_key(&key) {
                if create_missing {
                    to_create.push(key);
                } else {
                    return Err(FsError::NotFound);
                }
            }
        }
        Ok(to_create)
    }

    fn check_case_collision(&self, rel: &CanonicalRelPath) -> Result<(), FsError> {
        if !self.reject_case_collisions {
            return Ok(());
        }
        let key = rel.case_fold_key();
        if let Some(existing) = self.entries.get(&key)
            && existing.rel_path.as_str() != rel.as_str()
        {
            return Err(FsError::Io {
                context: "memory fs: case-folded path collision detected".to_owned(),
            });
        }
        Ok(())
    }

    fn has_direct_children(&self, dir_key: &CaseFoldKey) -> bool {
        let prefix = format!("{}/", dir_key.as_str());
        self.entries.keys().any(|k| k.as_str().starts_with(&prefix))
            || self.dirs.keys().any(|k| k.as_str().starts_with(&prefix))
    }

    fn entry_is_dir(&self, rel: &CanonicalRelPath) -> bool {
        let key = rel.case_fold_key();
        self.dirs.contains_key(&key) || self.has_direct_children(&key)
    }
}

/// In-memory [`SafeFs`] with fault injection and case-collision simulation.
#[derive(Debug, Clone, Default)]
pub struct MemoryFs {
    state: Arc<Mutex<MemoryState>>,
}

impl MemoryFs {
    /// Creates an empty [`MemoryFs`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a synthetic [`VerifiedRoot`] for in-memory tests.
    ///
    /// # Errors
    ///
    /// Never fails for the constant root string, but keeps a fallible signature
    /// consistent with [`OsFs::verify_root`].
    pub fn root() -> Result<VerifiedRoot, FsError> {
        VerifiedRoot::from_checked_string("/memory-root".to_owned()).map_err(|_| FsError::Io {
            context: "memory fs: invalid synthetic root".to_owned(),
        })
    }

    /// Fails the 1-indexed `n`-th [`SafeFs::write_atomic`] call with an injected error.
    pub fn fail_on_nth_write(&self, n: usize) {
        if let Ok(mut state) = self.state.lock() {
            state.fail_nth_write = Some(n);
        }
    }

    /// Forces [`SafeFs::try_lock_exclusive`] to return [`FsError::WouldBlock`].
    pub fn set_force_lock_busy(&self, busy: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.force_lock_busy = busy;
        }
    }

    /// Configures `create_symlink_relative` to return [`FsError::Unsupported`]
    /// (simulating Windows without Developer Mode).
    pub fn set_simulate_unsupported_symlinks(&self, unsupported: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.simulate_unsupported_symlinks = unsupported;
        }
    }

    /// Rejects writes that collide under [`CaseFoldKey`] with differing original case.
    pub fn set_reject_case_collisions(&self, reject: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.reject_case_collisions = reject;
        }
    }

    /// Returns the mode recorded for a directory, if created via `ensure_private_dir`.
    #[must_use]
    pub fn dir_mode(&self, rel: &CanonicalRelPath) -> Option<u32> {
        let state = self.state.lock().ok()?;
        let key = rel.case_fold_key();
        state.dirs.contains_key(&key).then_some(0o700)
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, MemoryState>, FsError> {
        self.state.lock().map_err(|_| FsError::Io {
            context: "memory fs: lock poisoned".to_owned(),
        })
    }
}

impl SafeFs for MemoryFs {
    fn read_file(&self, _root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<Vec<u8>, FsError> {
        let state = self.lock_state()?;
        let _ = state.ensure_ancestors_no_symlink(rel, false)?;
        let key = rel.case_fold_key();
        if state.dirs.contains_key(&key) {
            return Err(FsError::Io {
                context: "read file: entry is a directory".to_owned(),
            });
        }
        let entry = state.entries.get(&key).ok_or(FsError::NotFound)?;
        if entry.symlink_target.is_some() {
            return Err(FsError::SymlinkRefused);
        }
        Ok(entry.data.clone())
    }

    fn write_atomic(
        &self,
        _root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        data: &[u8],
        mode: u32,
    ) -> Result<(), FsError> {
        let mut state = self.lock_state()?;
        state.write_count += 1;
        if state.fail_nth_write == Some(state.write_count) {
            return Err(FsError::Io {
                context: "write atomic: injected failure".to_owned(),
            });
        }
        let to_create = state.ensure_ancestors_no_symlink(rel, true)?;
        let key = rel.case_fold_key();
        if state.dirs.contains_key(&key) {
            return Err(FsError::Io {
                context: "write atomic: target is a directory".to_owned(),
            });
        }
        state.check_case_collision(rel)?;
        for dir_key in to_create {
            let name = dir_key.as_str().to_owned();
            state.dirs.insert(dir_key, name);
        }
        let mtime_unix = state.next_mtime();
        state.entries.insert(
            key,
            MemoryEntry {
                rel_path: rel.clone(),
                data: data.to_vec(),
                symlink_target: None,
                mode: mode & 0o777,
                mtime_unix,
            },
        );
        Ok(())
    }

    fn read_link(&self, _root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<String, FsError> {
        let state = self.lock_state()?;
        let _ = state.ensure_ancestors_no_symlink(rel, false)?;
        let entry = state
            .entries
            .get(&rel.case_fold_key())
            .ok_or(FsError::NotFound)?;
        entry.symlink_target.clone().ok_or_else(|| FsError::Io {
            context: "read link: entry is not a symlink".to_owned(),
        })
    }

    fn list_dir(
        &self,
        _root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
    ) -> Result<Vec<DirEntry>, FsError> {
        let state = self.lock_state()?;
        let prefix = if let Some(dir_rel) = rel {
            let _ = state.ensure_ancestors_no_symlink(dir_rel, false)?;
            let key = dir_rel.case_fold_key();
            if let Some(entry) = state.entries.get(&key) {
                if entry.symlink_target.is_some() {
                    return Err(FsError::SymlinkRefused);
                }
                return Err(FsError::Io {
                    context: "list dir: entry is not a directory".to_owned(),
                });
            }
            if !state.entry_is_dir(dir_rel) {
                return Err(FsError::NotFound);
            }
            format!("{}/", key.as_str())
        } else {
            String::new()
        };

        let mut seen: BTreeMap<String, DirEntry> = BTreeMap::new();
        for (dir_key, original) in &state.dirs {
            if let Some(rest) = dir_key.as_str().strip_prefix(&prefix)
                && !rest.is_empty()
                && !rest.contains('/')
            {
                let name = original
                    .rsplit('/')
                    .next()
                    .unwrap_or(original.as_str())
                    .to_owned();
                seen.entry(name.clone()).or_insert(DirEntry {
                    name,
                    is_dir: true,
                    is_symlink: false,
                    size: 0,
                    mode: 0o700,
                    mtime_unix: 0,
                });
            }
        }
        for (key, entry) in &state.entries {
            if let Some(rest) = key.as_str().strip_prefix(&prefix)
                && !rest.is_empty()
                && !rest.contains('/')
            {
                let name = entry.rel_path.file_name().to_owned();
                seen.insert(
                    name.clone(),
                    DirEntry {
                        name,
                        is_dir: false,
                        is_symlink: entry.symlink_target.is_some(),
                        size: entry.symlink_target.as_ref().map_or_else(
                            || u64::try_from(entry.data.len()).unwrap_or(0),
                            |target| u64::try_from(target.len()).unwrap_or(0),
                        ),
                        mode: entry.mode,
                        mtime_unix: entry.mtime_unix,
                    },
                );
            }
        }
        Ok(seen.into_values().collect())
    }

    fn remove_file(&self, _root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<(), FsError> {
        let mut state = self.lock_state()?;
        let _ = state.ensure_ancestors_no_symlink(rel, false)?;
        let key = rel.case_fold_key();
        if state.entry_is_dir(rel) {
            return Err(FsError::Io {
                context: "remove file: entry is a directory".to_owned(),
            });
        }
        state.entries.remove(&key).ok_or(FsError::NotFound)?;
        Ok(())
    }

    fn metadata(&self, _root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<EntryMeta, FsError> {
        let state = self.lock_state()?;
        let _ = state.ensure_ancestors_no_symlink(rel, false)?;
        let key = rel.case_fold_key();
        if state.entry_is_dir(rel) {
            return Err(FsError::Io {
                context: "metadata: entry is not a regular file or symlink".to_owned(),
            });
        }
        let entry = state.entries.get(&key).ok_or(FsError::NotFound)?;
        let (kind, size) = match &entry.symlink_target {
            Some(target) => (
                EntryKind::Symlink {
                    target: target.clone(),
                },
                u64::try_from(target.len()).unwrap_or(0),
            ),
            None => (
                EntryKind::Regular,
                u64::try_from(entry.data.len()).unwrap_or(0),
            ),
        };
        Ok(EntryMeta {
            size,
            mode: entry.mode,
            mtime_unix: entry.mtime_unix,
            kind,
            digest: None,
        })
    }

    fn ensure_private_dir(
        &self,
        _root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
    ) -> Result<(), FsError> {
        let Some(dir_rel) = rel else {
            return Ok(());
        };
        let mut state = self.lock_state()?;
        let mut acc = String::new();
        for segment in dir_rel.as_str().split('/') {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(segment);
            let parsed = CanonicalRelPath::parse(&acc).map_err(|_| FsError::Io {
                context: "ensure private dir: invalid segment".to_owned(),
            })?;
            let key = parsed.case_fold_key();
            if let Some(existing) = state.entries.get(&key) {
                return Err(if existing.symlink_target.is_some() {
                    FsError::SymlinkRefused
                } else {
                    FsError::Io {
                        context: "ensure private dir: entry is not a directory".to_owned(),
                    }
                });
            }
            state.dirs.entry(key).or_insert_with(|| acc.clone());
        }
        Ok(())
    }

    fn try_lock_exclusive(
        &self,
        _root: &VerifiedRoot,
        rel: &CanonicalRelPath,
    ) -> Result<LockGuard, FsError> {
        let mut state = self.lock_state()?;
        if state.force_lock_busy {
            return Err(FsError::WouldBlock);
        }
        let to_create = state.ensure_ancestors_no_symlink(rel, true)?;
        let key = rel.case_fold_key();
        if let Some(entry) = state.entries.get(&key)
            && entry.symlink_target.is_some()
        {
            return Err(FsError::SymlinkRefused);
        }
        if state.locks.contains(&key) {
            return Err(FsError::WouldBlock);
        }
        for dir_key in to_create {
            let name = dir_key.as_str().to_owned();
            state.dirs.insert(dir_key, name);
        }
        state.locks.insert(key.clone());
        let shared = Arc::clone(&self.state);
        Ok(LockGuard::new(move || {
            if let Ok(mut guard) = shared.lock() {
                guard.locks.remove(&key);
            }
        }))
    }

    fn create_symlink_relative(
        &self,
        _root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        target: &str,
    ) -> Result<(), FsError> {
        validate_relative_symlink_target(rel, target)?;
        let mut state = self.lock_state()?;
        if state.simulate_unsupported_symlinks {
            return Err(FsError::Unsupported);
        }
        let to_create = state.ensure_ancestors_no_symlink(rel, true)?;
        let key = rel.case_fold_key();
        if state.entries.contains_key(&key) || state.dirs.contains_key(&key) {
            return Err(FsError::Io {
                context: "create symlink: destination already exists".to_owned(),
            });
        }
        for dir_key in to_create {
            let name = dir_key.as_str().to_owned();
            state.dirs.insert(dir_key, name);
        }
        let mtime_unix = state.next_mtime();
        state.entries.insert(
            key,
            MemoryEntry {
                rel_path: rel.clone(),
                data: Vec::new(),
                symlink_target: Some(target.to_owned()),
                mode: 0o777,
                mtime_unix,
            },
        );
        Ok(())
    }
}

/// Recorded invocation observed by [`FakeScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulerCall {
    /// Call to [`Scheduler::install`].
    Install {
        /// Target profile slug.
        slug: ProfileSlug,
        /// Requested schedule interval.
        interval: ScheduleInterval,
        /// Executable path passed to the scheduler.
        exe_path: String,
    },
    /// Call to [`Scheduler::remove`].
    Remove {
        /// Target profile slug.
        slug: ProfileSlug,
    },
    /// Call to [`Scheduler::status`].
    Status {
        /// Target profile slug.
        slug: ProfileSlug,
    },
}

#[derive(Debug, Default)]
struct FakeSchedulerState {
    calls: Vec<SchedulerCall>,
    status: Option<ScheduleStatus>,
    fail_next: Option<SchedulerError>,
}

/// Recording [`Scheduler`] double that never touches OS schedulers.
#[derive(Debug, Clone, Default)]
pub struct FakeScheduler {
    state: Arc<Mutex<FakeSchedulerState>>,
}

impl FakeScheduler {
    /// Creates an empty [`FakeScheduler`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the status returned by subsequent [`Scheduler::status`] calls.
    pub fn set_status(&self, status: ScheduleStatus) {
        if let Ok(mut state) = self.state.lock() {
            state.status = Some(status);
        }
    }

    /// Fails the next scheduler call with `err`.
    pub fn fail_next(&self, err: SchedulerError) {
        if let Ok(mut state) = self.state.lock() {
            state.fail_next = Some(err);
        }
    }

    /// Returns a snapshot of all recorded calls.
    #[must_use]
    pub fn calls(&self) -> Vec<SchedulerCall> {
        self.state
            .lock()
            .map_or_default(|state| state.calls.clone())
    }
}

impl Scheduler for FakeScheduler {
    fn install(
        &self,
        slug: &ProfileSlug,
        interval: ScheduleInterval,
        exe_path: &str,
    ) -> Result<(), SchedulerError> {
        let mut state = self.state.lock().map_err(|_| SchedulerError::Backend {
            context: "fake scheduler: lock poisoned".to_owned(),
        })?;
        state.calls.push(SchedulerCall::Install {
            slug: slug.clone(),
            interval,
            exe_path: exe_path.to_owned(),
        });
        if let Some(err) = state.fail_next.take() {
            return Err(err);
        }
        state.status = Some(ScheduleStatus::Installed {
            enabled: true,
            interval: Some(interval),
        });
        Ok(())
    }

    fn remove(&self, slug: &ProfileSlug) -> Result<(), SchedulerError> {
        let mut state = self.state.lock().map_err(|_| SchedulerError::Backend {
            context: "fake scheduler: lock poisoned".to_owned(),
        })?;
        state
            .calls
            .push(SchedulerCall::Remove { slug: slug.clone() });
        if let Some(err) = state.fail_next.take() {
            return Err(err);
        }
        state.status = Some(ScheduleStatus::NotInstalled);
        Ok(())
    }

    fn status(&self, slug: &ProfileSlug) -> Result<ScheduleStatus, SchedulerError> {
        let mut state = self.state.lock().map_err(|_| SchedulerError::Backend {
            context: "fake scheduler: lock poisoned".to_owned(),
        })?;
        state
            .calls
            .push(SchedulerCall::Status { slug: slug.clone() });
        if let Some(err) = state.fail_next.take() {
            return Err(err);
        }
        Ok(state.status.unwrap_or(ScheduleStatus::NotInstalled))
    }
}

/// Isolated `TempDir` environment with zero `std::env::set_var` mutations.
pub struct TestEnv {
    /// Owns the temporary root directory deleted on drop.
    pub tempdir: TempDir,
    /// Injected `EnvPaths` rooted strictly under `tempdir`.
    pub paths: EnvPaths,
    /// Real [`OsFs`] instance scoped to verified roots inside `tempdir`.
    pub fs: OsFs,
    /// Recording scheduler double.
    pub scheduler: FakeScheduler,
    /// Verified home directory root (`<tempdir>/home`).
    pub home_root: VerifiedRoot,
    /// Verified config root (`<tempdir>/config`).
    pub config_root: VerifiedRoot,
    /// Verified data root (`<tempdir>/data`).
    pub data_root: VerifiedRoot,
    /// Verified store root (`<tempdir>/data/bak/v2/store`).
    pub store_root: VerifiedRoot,
    /// Verified state root (`<tempdir>/state/bak/v2`).
    pub state_root: VerifiedRoot,
}

impl TestEnv {
    /// Creates an isolated directory layout with `home/`, `config/bak/v2/`,
    /// `data/bak/v2/store/`, and `state/bak/v2/`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if creating temporary directories or verifying roots fails.
    pub fn new() -> Result<Self, FsError> {
        let tempdir = TempDir::new().map_err(|err| FsError::Io {
            context: format!("create test env tempdir: {:?}", err.kind()),
        })?;
        let base = tempdir.path();
        let home_dir = base.join("home");
        let config_dir = base.join("config");
        let data_dir = base.join("data");
        let state_base = base.join("state");

        let platform = current_platform();
        let paths = EnvPaths::from_roots(
            platform,
            home_dir.clone(),
            config_dir.clone(),
            data_dir.clone(),
            Some(state_base),
        );

        for dir in [
            home_dir.as_path(),
            config_dir.as_path(),
            data_dir.as_path(),
            paths.store_dir.as_path(),
            paths.state_dir.as_path(),
            paths.config_file.parent().unwrap_or(config_dir.as_path()),
        ] {
            create_dir_all_private(dir)?;
        }

        let home_root = OsFs::verify_root(&home_dir)?;
        let config_root = OsFs::verify_root(&config_dir)?;
        let data_root = OsFs::verify_root(&data_dir)?;
        let store_root = OsFs::verify_root(&paths.store_dir)?;
        let state_root = OsFs::verify_root(&paths.state_dir)?;

        Ok(Self {
            tempdir,
            paths,
            fs: OsFs::new(),
            scheduler: FakeScheduler::new(),
            home_root,
            config_root,
            data_root,
            store_root,
            state_root,
        })
    }

    /// Returns the filesystem path to the isolated home directory.
    #[must_use]
    pub fn home_path(&self) -> PathBuf {
        self.paths.home_dir.clone()
    }
}

const fn current_platform() -> OsPlatform {
    #[cfg(target_os = "macos")]
    {
        OsPlatform::MacOs
    }
    #[cfg(target_os = "windows")]
    {
        OsPlatform::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        OsPlatform::Linux
    }
}

fn create_dir_all_private(dir: &std::path::Path) -> Result<(), FsError> {
    std::fs::create_dir_all(dir).map_err(|err| FsError::Io {
        context: format!("create test env dir: {:?}", err.kind()),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|err| {
            FsError::Io {
                context: format!("chmod test env dir: {:?}", err.kind()),
            }
        })?;
    }
    Ok(())
}
