use crate::{api::TorrentIdOrHash, bitv::BitV, type_aliases::BF};

#[async_trait::async_trait]
pub trait BitVFactory: Send + Sync {
    async fn load(&self, id: TorrentIdOrHash) -> anyhow::Result<Option<Box<dyn BitV>>>;
    async fn clear(&self, id: TorrentIdOrHash) -> anyhow::Result<()>;
    async fn store_initial_check(
        &self,
        id: TorrentIdOrHash,
        b: BF,
    ) -> anyhow::Result<Box<dyn BitV>>;
}

pub struct NonPersistentBitVFactory {}

#[async_trait::async_trait]
impl BitVFactory for NonPersistentBitVFactory {
    async fn load(&self, _: TorrentIdOrHash) -> anyhow::Result<Option<Box<dyn BitV>>> {
        Ok(None)
    }

    async fn clear(&self, _id: TorrentIdOrHash) -> anyhow::Result<()> {
        Ok(())
    }

    async fn store_initial_check(
        &self,
        _id: TorrentIdOrHash,
        b: BF,
    ) -> anyhow::Result<Box<dyn BitV>> {
        Ok(Box::new(b))
    }
}

/// dm patch: fast resume without librqbit's session store (dm keeps its own list of
/// torrents). Each torrent's have-pieces bitfield is kept in `<folder>/<info hash>.bitv`,
/// so a restarted torrent checks a sample of its pieces instead of reading all its files.
/// The bitfield is updated as pieces arrive.
pub struct FolderBitVFactory {
    folder: std::path::PathBuf,
    spawner: crate::spawn_utils::BlockingSpawner,
}

impl FolderBitVFactory {
    pub async fn new(
        folder: std::path::PathBuf,
        spawner: crate::spawn_utils::BlockingSpawner,
    ) -> anyhow::Result<Self> {
        use anyhow::Context;
        tokio::fs::create_dir_all(&folder)
            .await
            .with_context(|| format!("error creating {folder:?}"))?;
        Ok(Self { folder, spawner })
    }

    /// The file a torrent's bitfield is kept in.
    pub fn file(folder: &std::path::Path, info_hash: &librqbit_core::Id20) -> std::path::PathBuf {
        folder.join(format!("{}.bitv", info_hash.as_string()))
    }
}

#[async_trait::async_trait]
impl BitVFactory for FolderBitVFactory {
    async fn load(&self, id: TorrentIdOrHash) -> anyhow::Result<Option<Box<dyn BitV>>> {
        let TorrentIdOrHash::Hash(h) = id else {
            return Ok(None);
        };
        let file = Self::file(&self.folder, &h);
        match crate::bitv::DiskBackedBitV::new(file, self.spawner.clone()).await {
            Ok(b) => Ok(Some(b.into_dyn())),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn clear(&self, id: TorrentIdOrHash) -> anyhow::Result<()> {
        let TorrentIdOrHash::Hash(h) = id else {
            return Ok(());
        };
        match tokio::fs::remove_file(Self::file(&self.folder, &h)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    async fn store_initial_check(
        &self,
        id: TorrentIdOrHash,
        b: BF,
    ) -> anyhow::Result<Box<dyn BitV>> {
        use anyhow::Context;
        let TorrentIdOrHash::Hash(h) = id else {
            return Ok(Box::new(b));
        };
        let file = Self::file(&self.folder, &h);
        let tmp = file.with_extension("bitv.tmp");
        tokio::fs::write(&tmp, b.as_raw_slice())
            .await
            .with_context(|| format!("error writing {tmp:?}"))?;
        tokio::fs::rename(&tmp, &file)
            .await
            .with_context(|| format!("error renaming {tmp:?} to {file:?}"))?;
        Ok(crate::bitv::DiskBackedBitV::new(file, self.spawner.clone())
            .await?
            .into_dyn())
    }
}
