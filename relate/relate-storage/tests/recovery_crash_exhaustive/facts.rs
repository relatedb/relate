//! What differs per codec in the crash model, in one place: where the
//! checkpoint anchor and the WAL live, whether the publication is journaled,
//! where the id allocators start, and what the workload must carry. Every
//! other module asks [`CodecFacts`]; none re-derives a codec question.

use std::sync::Arc;

use relate_storage::{CodecOpenConfig, FolderOpen, OpenMode, SnapshotCodecKind, StoreTarget, Vfs};
use relate_test_support::crash_vfs::PersistenceBound;
use relate_test_support::folder_verify::SyntheticJsonCodec;
pub(crate) use relate_test_support::folder_verify::JOURNAL_INTENT as FOLDER_JOURNAL_INTENT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodecFacts(SnapshotCodecKind);

impl CodecFacts {
    pub fn of(codec: SnapshotCodecKind) -> Self {
        Self(codec)
    }

    pub fn open_config(self) -> Option<CodecOpenConfig> {
        match self.0 {
            SnapshotCodecKind::Folder => Some(CodecOpenConfig::Folder(FolderOpen::new(Arc::new(
                SyntheticJsonCodec::new(),
            )))),
            _ => None,
        }
    }

    pub fn open_target(self, vfs: Arc<dyn Vfs>) -> relate_core::Result<StoreTarget> {
        StoreTarget::from_vfs_with_codec_opening(
            vfs,
            self.0,
            OpenMode::OpenOrCreate,
            self.open_config(),
        )
    }

    pub fn anchor(self) -> &'static str {
        self.0.checkpoint_image()
    }

    pub fn payload_image(self) -> Option<&'static str> {
        match self.0 {
            SnapshotCodecKind::Json => Some(self.anchor()),
            _ => None,
        }
    }

    pub fn wal_dir(self) -> &'static str {
        self.0.wal_dir()
    }

    pub fn journal_intent(self) -> Option<&'static str> {
        self.0.is_folder_store().then_some(FOLDER_JOURNAL_INTENT)
    }

    pub fn id_allocator_floor(self) -> u64 {
        u64::from(self.0.is_folder_store())
    }

    pub fn node_name_key(self) -> Option<&'static str> {
        self.0.is_folder_store().then_some("name")
    }

    pub fn sampled_bound(self) -> PersistenceBound {
        PersistenceBound::default()
    }
}
