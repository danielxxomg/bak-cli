//! In-memory [`SafeFs`] mock with operation counters and fault injection for tests.

#![expect(clippy::unwrap_used, reason = "in-memory test harness")]

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bak_core::{
    CanonicalRelPath, DirEntry, EntryKind, EntryMeta, FsError, LockGuard, SafeFs, VerifiedRoot,
};

#[derive(Debug, Clone)]
enum Node {
    File {
        data: Vec<u8>,
        mode: u32,
        mtime_unix: i64,
    },
    Symlink {
        target: String,
        mode: u32,
        mtime_unix: i64,
    },
}

#[derive(Debug, Default)]
struct MockState {
    dirs: BTreeMap<String, HashSet<String>>,
    nodes: BTreeMap<String, Node>,
    locked_paths: HashSet<String>,
    fail_write_at: Option<usize>,
    write_attempts: usize,
    write_calls: usize,
    dir_create_calls: usize,
    remove_calls: usize,
    lock_calls: usize,
    read_calls: usize,
    blob_read_calls: usize,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MockFs {
    state: Arc<Mutex<MockState>>,
    clock: Arc<AtomicUsize>,
    symlink_supported: Arc<AtomicBool>,
}

impl MockFs {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState::default())),
            clock: Arc::new(AtomicUsize::new(1_700_000_000)),
            symlink_supported: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(crate) fn seed_file(&self, root: &VerifiedRoot, raw_path: &str, data: &[u8], mode: u32) {
        let rel = CanonicalRelPath::parse(raw_path).unwrap();
        let mut st = self.state.lock().unwrap();
        ensure_parent_dirs(&mut st, root.as_str(), rel.as_str());
        let key = full_key(root.as_str(), rel.as_str());
        let mtime_unix = i64::try_from(self.clock.fetch_add(1, Ordering::SeqCst)).unwrap();
        st.nodes.insert(
            key,
            Node::File {
                data: data.to_vec(),
                mode,
                mtime_unix,
            },
        );
    }

    pub(crate) fn raw_read(&self, root: &VerifiedRoot, raw_path: &str) -> Option<Vec<u8>> {
        let rel = CanonicalRelPath::parse(raw_path).unwrap();
        let st = self.state.lock().unwrap();
        match st.nodes.get(&full_key(root.as_str(), rel.as_str())) {
            Some(Node::File { data, .. }) => Some(data.clone()),
            _ => None,
        }
    }

    pub(crate) fn raw_mode(&self, root: &VerifiedRoot, raw_path: &str) -> Option<u32> {
        let rel = CanonicalRelPath::parse(raw_path).unwrap();
        let st = self.state.lock().unwrap();
        match st.nodes.get(&full_key(root.as_str(), rel.as_str())) {
            Some(Node::File { mode, .. } | Node::Symlink { mode, .. }) => Some(*mode),
            None => None,
        }
    }

    pub(crate) fn exists(&self, root: &VerifiedRoot, raw_path: &str) -> bool {
        let rel = CanonicalRelPath::parse(raw_path).unwrap();
        let st = self.state.lock().unwrap();
        st.nodes
            .contains_key(&full_key(root.as_str(), rel.as_str()))
    }

    pub(crate) fn remove_raw(&self, root: &VerifiedRoot, raw_path: &str) {
        let rel = CanonicalRelPath::parse(raw_path).unwrap();
        let mut st = self.state.lock().unwrap();
        st.nodes.remove(&full_key(root.as_str(), rel.as_str()));
    }

    pub(crate) fn fail_next_write_attempt(&self, attempt_number_1_based: usize) {
        let mut st = self.state.lock().unwrap();
        st.write_attempts = 0;
        st.fail_write_at = Some(attempt_number_1_based);
    }

    pub(crate) fn pre_lock(&self, root: &VerifiedRoot, raw_path: &str) {
        let rel = CanonicalRelPath::parse(raw_path).unwrap();
        let mut st = self.state.lock().unwrap();
        st.locked_paths
            .insert(full_key(root.as_str(), rel.as_str()));
    }

    pub(crate) fn reset_counters(&self) {
        let mut st = self.state.lock().unwrap();
        st.write_calls = 0;
        st.dir_create_calls = 0;
        st.remove_calls = 0;
        st.lock_calls = 0;
        st.read_calls = 0;
        st.blob_read_calls = 0;
    }

    pub(crate) fn blob_read_calls(&self) -> usize {
        self.state.lock().unwrap().blob_read_calls
    }

    pub(crate) fn mutation_counts(&self) -> (usize, usize, usize, usize) {
        let st = self.state.lock().unwrap();
        (
            st.write_calls,
            st.dir_create_calls,
            st.remove_calls,
            st.lock_calls,
        )
    }
}

impl SafeFs for MockFs {
    fn read_file(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<Vec<u8>, FsError> {
        let mut st = self.state.lock().unwrap();
        st.read_calls += 1;
        if rel.as_str().starts_with("blobs/sha256/") {
            st.blob_read_calls += 1;
        }
        match st.nodes.get(&full_key(root.as_str(), rel.as_str())) {
            Some(Node::File { data, .. }) => Ok(data.clone()),
            Some(Node::Symlink { .. }) => Err(FsError::SymlinkRefused),
            None => Err(FsError::NotFound),
        }
    }

    fn write_atomic(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        data: &[u8],
        mode: u32,
    ) -> Result<(), FsError> {
        let mut st = self.state.lock().unwrap();
        st.write_calls += 1;
        st.write_attempts += 1;
        if st.fail_write_at == Some(st.write_attempts) {
            st.fail_write_at = None;
            return Err(FsError::Io {
                context: "injected atomic write failure".to_owned(),
            });
        }
        ensure_parent_dirs(&mut st, root.as_str(), rel.as_str());
        let key = full_key(root.as_str(), rel.as_str());
        let mtime_unix = i64::try_from(self.clock.fetch_add(1, Ordering::SeqCst)).unwrap();
        st.nodes.insert(
            key,
            Node::File {
                data: data.to_vec(),
                mode,
                mtime_unix,
            },
        );
        Ok(())
    }

    fn read_link(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<String, FsError> {
        let st = self.state.lock().unwrap();
        match st.nodes.get(&full_key(root.as_str(), rel.as_str())) {
            Some(Node::Symlink { target, .. }) => Ok(target.clone()),
            Some(Node::File { .. }) => Err(FsError::Io {
                context: "entry is not a symlink".to_owned(),
            }),
            None => Err(FsError::NotFound),
        }
    }

    fn list_dir(
        &self,
        root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
    ) -> Result<Vec<DirEntry>, FsError> {
        let st = self.state.lock().unwrap();
        let dir_prefix = match rel {
            Some(r) => format!("{}/", full_key(root.as_str(), r.as_str())),
            None => format!("{}/", root.as_str().trim_end_matches('/')),
        };
        let dir_key = dir_prefix.trim_end_matches('/');

        let mut seen: BTreeMap<String, DirEntry> = BTreeMap::new();
        let mut found_dir = st.dirs.contains_key(dir_key);

        for (key, node) in &st.nodes {
            if let Some(rest) = key.strip_prefix(&dir_prefix) {
                found_dir = true;
                if let Some((child_dir, _)) = rest.split_once('/') {
                    seen.entry(child_dir.to_owned())
                        .or_insert_with(|| DirEntry {
                            name: child_dir.to_owned(),
                            is_dir: true,
                            is_symlink: false,
                            size: 0,
                            mode: 0o700,
                            mtime_unix: 0,
                        });
                } else {
                    let (is_symlink, size, mode, mtime_unix) = match node {
                        Node::File {
                            data,
                            mode,
                            mtime_unix,
                        } => (false, data.len() as u64, *mode, *mtime_unix),
                        Node::Symlink {
                            target,
                            mode,
                            mtime_unix,
                        } => (true, target.len() as u64, *mode, *mtime_unix),
                    };
                    seen.insert(
                        rest.to_owned(),
                        DirEntry {
                            name: rest.to_owned(),
                            is_dir: false,
                            is_symlink,
                            size,
                            mode,
                            mtime_unix,
                        },
                    );
                }
            }
        }

        for d in st.dirs.keys() {
            if let Some(rest) = d.strip_prefix(&dir_prefix) {
                found_dir = true;
                if !rest.is_empty() && !rest.contains('/') {
                    seen.entry(rest.to_owned()).or_insert_with(|| DirEntry {
                        name: rest.to_owned(),
                        is_dir: true,
                        is_symlink: false,
                        size: 0,
                        mode: 0o700,
                        mtime_unix: 0,
                    });
                }
            }
        }

        if !found_dir {
            return Err(FsError::NotFound);
        }

        Ok(seen.into_values().collect())
    }

    fn remove_file(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<(), FsError> {
        let mut st = self.state.lock().unwrap();
        st.remove_calls += 1;
        let key = full_key(root.as_str(), rel.as_str());
        if st.nodes.remove(&key).is_some() {
            Ok(())
        } else {
            Err(FsError::NotFound)
        }
    }

    fn metadata(&self, root: &VerifiedRoot, rel: &CanonicalRelPath) -> Result<EntryMeta, FsError> {
        let st = self.state.lock().unwrap();
        match st.nodes.get(&full_key(root.as_str(), rel.as_str())) {
            Some(Node::File {
                data,
                mode,
                mtime_unix,
            }) => Ok(EntryMeta {
                size: data.len() as u64,
                mode: *mode,
                mtime_unix: *mtime_unix,
                kind: EntryKind::Regular,
                digest: None,
            }),
            Some(Node::Symlink {
                target,
                mode,
                mtime_unix,
            }) => Ok(EntryMeta {
                size: target.len() as u64,
                mode: *mode,
                mtime_unix: *mtime_unix,
                kind: EntryKind::Symlink {
                    target: target.clone(),
                },
                digest: None,
            }),
            None => Err(FsError::NotFound),
        }
    }

    fn ensure_private_dir(
        &self,
        root: &VerifiedRoot,
        rel: Option<&CanonicalRelPath>,
    ) -> Result<(), FsError> {
        let mut st = self.state.lock().unwrap();
        st.dir_create_calls += 1;
        let base = root.as_str().trim_end_matches('/');
        st.dirs.entry(base.to_owned()).or_default();
        if let Some(r) = rel {
            let mut acc = base.to_owned();
            for seg in r.as_str().split('/') {
                acc.push('/');
                acc.push_str(seg);
                st.dirs.entry(acc.clone()).or_default();
            }
        }
        Ok(())
    }

    fn try_lock_exclusive(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
    ) -> Result<LockGuard, FsError> {
        let key = full_key(root.as_str(), rel.as_str());
        let mut st = self.state.lock().unwrap();
        st.lock_calls += 1;
        if st.locked_paths.contains(&key) {
            return Err(FsError::WouldBlock);
        }
        st.locked_paths.insert(key.clone());
        let state = Arc::clone(&self.state);
        Ok(LockGuard::new(move || {
            let mut inner = state.lock().unwrap();
            inner.locked_paths.remove(&key);
        }))
    }

    fn create_symlink_relative(
        &self,
        root: &VerifiedRoot,
        rel: &CanonicalRelPath,
        target: &str,
    ) -> Result<(), FsError> {
        if !self.symlink_supported.load(Ordering::SeqCst) {
            return Err(FsError::Unsupported);
        }
        let mut st = self.state.lock().unwrap();
        st.write_calls += 1;
        ensure_parent_dirs(&mut st, root.as_str(), rel.as_str());
        let key = full_key(root.as_str(), rel.as_str());
        let mtime_unix = i64::try_from(self.clock.fetch_add(1, Ordering::SeqCst)).unwrap();
        st.nodes.insert(
            key,
            Node::Symlink {
                target: target.to_owned(),
                mode: 0o777,
                mtime_unix,
            },
        );
        Ok(())
    }
}

fn full_key(root: &str, rel: &str) -> String {
    format!("{}/{}", root.trim_end_matches('/'), rel)
}

fn ensure_parent_dirs(st: &mut MockState, root: &str, rel: &str) {
    let base = root.trim_end_matches('/');
    st.dirs.entry(base.to_owned()).or_default();
    let Some((parent, _)) = rel.rsplit_once('/') else {
        return;
    };
    let mut acc = base.to_owned();
    for seg in parent.split('/') {
        acc.push('/');
        acc.push_str(seg);
        st.dirs.entry(acc.clone()).or_default();
    }
}
