use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use relate_core::{Node, PropertyMap, Value};
use relate_executor::Graph;

use crate::codec::folder::FolderFiles;
use crate::codec::SnapshotCodecKind;
use crate::vfs::NativeVfs;
use crate::StoreTarget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SpyEvent {
    ReadOpen(String),
    Metadata(String),
    ListDir(String),
    SyncAll(String),
    Barrier(String),
    Rename { from: String, to: String },
    RemoveBatch(Vec<String>),
    RemoveDirAll(String),
    SyncDir(String),
}

#[derive(Default)]
pub(super) struct SpyLog {
    pub(super) events: Vec<SpyEvent>,
}

impl SpyLog {
    fn record(log: &Mutex<Self>, event: SpyEvent) {
        log.lock().unwrap().events.push(event);
    }

    pub(super) fn of<'a, T>(&'a self, f: impl FnMut(&'a SpyEvent) -> Option<T>) -> Vec<T> {
        self.events.iter().filter_map(f).collect()
    }

    pub(super) fn read_opens(&self) -> Vec<&str> {
        self.of(|e| match e {
            SpyEvent::ReadOpen(path) => Some(path.as_str()),
            _ => None,
        })
    }

    pub(super) fn metadata(&self) -> Vec<&str> {
        self.of(|e| match e {
            SpyEvent::Metadata(path) => Some(path.as_str()),
            _ => None,
        })
    }

    pub(super) fn list_dirs(&self) -> Vec<&str> {
        self.of(|e| match e {
            SpyEvent::ListDir(path) => Some(path.as_str()),
            _ => None,
        })
    }

    pub(super) fn sync_alls(&self) -> Vec<&str> {
        self.of(|e| match e {
            SpyEvent::SyncAll(path) => Some(path.as_str()),
            _ => None,
        })
    }

    pub(super) fn barriers(&self) -> Vec<&str> {
        self.of(|e| match e {
            SpyEvent::Barrier(path) => Some(path.as_str()),
            _ => None,
        })
    }

    pub(super) fn renames(&self) -> Vec<(&str, &str)> {
        self.of(|e| match e {
            SpyEvent::Rename { from, to } => Some((from.as_str(), to.as_str())),
            _ => None,
        })
    }

    pub(super) fn remove_batches(&self) -> Vec<&[String]> {
        self.of(|e| match e {
            SpyEvent::RemoveBatch(paths) => Some(paths.as_slice()),
            _ => None,
        })
    }
}

pub(super) struct SpyVfs {
    pub(super) inner: Arc<dyn crate::Vfs>,
    log: Arc<Mutex<SpyLog>>,
}

impl SpyVfs {
    pub(super) fn new(inner: Arc<dyn crate::Vfs>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            log: Arc::new(Mutex::new(SpyLog::default())),
        })
    }

    pub(super) fn take(&self) -> SpyLog {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}

struct SpyFile {
    path: String,
    inner: Box<dyn crate::VfsFile>,
    log: Arc<Mutex<SpyLog>>,
}

impl crate::VfsFile for SpyFile {
    fn write_all(&mut self, buf: &[u8]) -> relate_core::Result<()> {
        self.inner.write_all(buf)
    }
    fn read_exact(&mut self, buf: &mut [u8]) -> relate_core::Result<()> {
        self.inner.read_exact(buf)
    }
    fn seek(&mut self, pos: std::io::SeekFrom) -> relate_core::Result<u64> {
        self.inner.seek(pos)
    }
    fn sync_all(&mut self) -> relate_core::Result<()> {
        self.inner.sync_all()?;
        SpyLog::record(&self.log, SpyEvent::SyncAll(self.path.clone()));
        Ok(())
    }
    fn durability_barrier(&mut self) -> relate_core::Result<()> {
        self.inner.durability_barrier()?;
        SpyLog::record(&self.log, SpyEvent::Barrier(self.path.clone()));
        Ok(())
    }
    fn set_len(&mut self, len: u64) -> relate_core::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> relate_core::Result<u64> {
        self.inner.len()
    }
}

impl crate::Vfs for SpyVfs {
    fn durable(&self) -> bool {
        self.inner.durable()
    }
    fn create_dir_all(&self, path: &str) -> relate_core::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn create_dir_all_for_atomic(&self, path: &str) -> relate_core::Result<()> {
        self.inner.create_dir_all_for_atomic(path)
    }
    fn list_dir(&self, path: &str) -> relate_core::Result<Vec<String>> {
        let entries = self.inner.list_dir(path)?;
        SpyLog::record(&self.log, SpyEvent::ListDir(path.to_string()));
        Ok(entries)
    }
    fn exists(&self, path: &str) -> relate_core::Result<bool> {
        self.inner.exists(path)
    }
    fn metadata(&self, path: &str) -> relate_core::Result<crate::VfsMeta> {
        let meta = self.inner.metadata(path)?;
        SpyLog::record(&self.log, SpyEvent::Metadata(path.to_string()));
        Ok(meta)
    }
    fn open(
        &self,
        path: &str,
        opts: crate::VfsOpen,
    ) -> relate_core::Result<Box<dyn crate::VfsFile>> {
        let inner = self.inner.open(path, opts)?;
        if opts.reads_only() {
            SpyLog::record(&self.log, SpyEvent::ReadOpen(path.to_string()));
        }
        Ok(Box::new(SpyFile {
            path: path.to_string(),
            inner,
            log: Arc::clone(&self.log),
        }))
    }
    fn open_exclusive(&self, path: &str) -> relate_core::Result<Option<Box<dyn crate::VfsFile>>> {
        Ok(self.inner.open_exclusive(path)?.map(|inner| {
            Box::new(SpyFile {
                path: path.to_string(),
                inner,
                log: Arc::clone(&self.log),
            }) as Box<dyn crate::VfsFile>
        }))
    }
    fn remove_file(&self, path: &str) -> relate_core::Result<()> {
        self.inner.remove_file(path)
    }
    fn remove_files(&self, paths: &[String]) -> relate_core::Result<()> {
        self.inner.remove_files(paths)?;
        SpyLog::record(&self.log, SpyEvent::RemoveBatch(paths.to_vec()));
        Ok(())
    }
    fn remove_dir_all(&self, path: &str) -> relate_core::Result<()> {
        self.inner.remove_dir_all(path)?;
        SpyLog::record(&self.log, SpyEvent::RemoveDirAll(path.to_string()));
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> relate_core::Result<()> {
        self.inner.rename(from, to)?;
        SpyLog::record(
            &self.log,
            SpyEvent::Rename {
                from: from.to_string(),
                to: to.to_string(),
            },
        );
        Ok(())
    }
    fn sync_dir(&self, path: &str) -> relate_core::Result<()> {
        self.inner.sync_dir(path)?;
        SpyLog::record(&self.log, SpyEvent::SyncDir(path.to_string()));
        Ok(())
    }
}

pub(super) fn three_person_graph() -> Graph {
    let graph = Graph::default();
    for (id, name) in [(1, "Ada"), (2, "Grace"), (3, "Lin")] {
        graph
            .load_checkpoint_node(Node::new(
                id,
                Arc::new(vec!["Person".to_string()]),
                PropertyMap::share(BTreeMap::from([(
                    "name".to_string(),
                    Value::String(Arc::from(name)),
                )])),
            ))
            .unwrap();
    }
    graph.set_next_node_id(4);
    graph.set_next_rel_id(1);
    graph.set_commit_ts(1);
    graph
}

pub(super) struct SpyVault {
    pub(super) dir: tempfile::TempDir,
    pub(super) graph: Graph,
    pub(super) spy: Arc<SpyVfs>,
    pub(super) target: StoreTarget,
}

impl SpyVault {
    #[expect(
        clippy::clone_on_ref_ptr,
        reason = "unsizing coercion blocks Arc::clone"
    )]
    pub(super) fn checkpointed(graph: Graph) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let spy = SpyVfs::new(Arc::new(NativeVfs::new(dir.path())));
        let target = StoreTarget::from_vfs_with_codec_opening(
            spy.clone(),
            SnapshotCodecKind::Markdown,
            crate::OpenMode::OpenOrCreate,
            None,
        )
        .unwrap();
        crate::checkpoint(&target, &graph, None).unwrap();
        spy.take();
        Self {
            dir,
            graph,
            spy,
            target,
        }
    }

    pub(super) fn three_persons() -> Self {
        Self::checkpointed(three_person_graph())
    }

    pub(super) fn class(&self) -> FolderFiles<'_> {
        FolderFiles::of_store(&self.target)
    }
}
