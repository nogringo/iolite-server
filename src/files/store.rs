//! The files on the disk, and for whom each is kept.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Duration;

use anyhow::Context;
use nostr::prelude::*;
use sqlx::Row;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use tokio::sync::Mutex;

/// Who a file is kept for.
pub enum Holders {
    /// Open to all who have the address. This key can delete it.
    Link(PublicKey),
    Readers(Vec<PublicKey>),
}

pub struct Store {
    db: SqlitePool,
    dir: PathBuf,
    max_bytes: u64,
    retention: Duration,
    count: AtomicU64,
    bytes: AtomicU64,
    /// Bytes of the uploads that run.
    coming: Arc<AtomicU64>,
    /// So a file that goes is never one that just came.
    changes: Mutex<()>,
}

/// Room for a file that comes, and its place until it is kept. Both are given back when it is dropped.
pub struct Upload {
    pub path: PathBuf,
    bytes: u64,
    coming: Arc<AtomicU64>,
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.coming.fetch_sub(self.bytes, SeqCst);
        // Gone already when the file was kept.
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Store {
    pub async fn open(dir: PathBuf, max_bytes: u64, retention: Duration) -> anyhow::Result<Self> {
        let coming = dir.join("coming");
        let _ = std::fs::remove_dir_all(&coming);
        for needed in [&coming, &dir.join("kept")] {
            std::fs::create_dir_all(needed)
                .with_context(|| format!("cannot create {}", needed.display()))?;
        }
        let options = SqliteConnectOptions::new()
            .filename(dir.join("files.sqlite"))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let db = SqlitePoolOptions::new().max_connections(4);
        let db = db
            .connect_with(options)
            .await
            .context("cannot open the list of the files")?;
        sqlx::migrate!("./migrations").run(&db).await?;
        let store = Self {
            db,
            dir,
            max_bytes,
            retention,
            count: AtomicU64::default(),
            bytes: AtomicU64::default(),
            coming: Arc::default(),
            changes: Mutex::default(),
        };
        store.delete_unknown().await?;
        let stored = sqlx::query("SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files");
        let stored = stored.fetch_one(&store.db).await?;
        store
            .count
            .store(stored.try_get::<i64, _>(0)? as u64, SeqCst);
        store
            .bytes
            .store(stored.try_get::<i64, _>(1)? as u64, SeqCst);
        Ok(store)
    }

    pub async fn close(&self) {
        self.db.close().await;
    }

    fn path_of(&self, hash: &str) -> PathBuf {
        self.dir.join("kept").join(&hash[..2]).join(hash)
    }

    /// Those of a server that stopped between the two steps of `keep`.
    async fn delete_unknown(&self) -> anyhow::Result<()> {
        for folder in std::fs::read_dir(self.dir.join("kept"))? {
            let folder = folder?.path();
            if !folder.is_dir() {
                continue;
            }
            for file in std::fs::read_dir(folder)? {
                let file = file?;
                let hash = file.file_name().to_string_lossy().into_owned();
                let known = sqlx::query("SELECT 1 FROM files WHERE hash = ?")
                    .bind(hash)
                    .fetch_optional(&self.db)
                    .await?;
                if known.is_none() {
                    std::fs::remove_file(file.path())?;
                }
            }
        }
        Ok(())
    }

    /// How many files, and their bytes.
    pub fn stored(&self) -> (u64, u64) {
        (self.count.load(SeqCst), self.bytes.load(SeqCst))
    }

    pub async fn is_healthy(&self) -> bool {
        let read = sqlx::query("SELECT 1 FROM files LIMIT 1");
        read.fetch_optional(&self.db).await.is_ok()
    }

    pub fn has_room(&self, bytes: u64) -> bool {
        self.stored().1 + self.coming.load(SeqCst) + bytes <= self.max_bytes
    }

    /// None when the server is full.
    pub fn begin(&self, bytes: u64) -> anyhow::Result<Option<Upload>> {
        let mut name = [0; 16];
        getrandom::fill(&mut name)?;
        let name = name.map(|byte| format!("{byte:02x}")).concat();
        self.coming.fetch_add(bytes, SeqCst);
        let upload = Upload {
            path: self.dir.join("coming").join(name),
            bytes,
            coming: self.coming.clone(),
        };
        Ok(self.has_room(0).then_some(upload))
    }

    /// Its time starts again when it was here already.
    pub async fn keep(
        &self,
        upload: Upload,
        hash: &str,
        holders: &Holders,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let path = self.path_of(hash);
        let _turn = self.changes.lock().await;
        if let Some(folder) = path.parent() {
            tokio::fs::create_dir_all(folder).await?;
        }
        tokio::fs::rename(&upload.path, &path).await?;
        let mut change = self.db.begin().await?;
        let added =
            sqlx::query("INSERT INTO files (hash, size) VALUES (?, ?) ON CONFLICT DO NOTHING")
                .bind(hash)
                .bind(upload.bytes as i64)
                .execute(&mut *change)
                .await?
                .rows_affected();
        let (pubkeys, by_link) = match holders {
            Holders::Link(pubkey) => (std::slice::from_ref(pubkey), true),
            Holders::Readers(readers) => (readers.as_slice(), false),
        };
        for pubkey in pubkeys {
            sqlx::query(
                "INSERT INTO holds (hash, pubkey, by_link, uploaded_at) VALUES (?, ?, ?, ?) \
                 ON CONFLICT DO UPDATE SET uploaded_at = excluded.uploaded_at",
            )
            .bind(hash)
            .bind(pubkey.to_hex())
            .bind(by_link)
            .bind(now.as_secs() as i64)
            .execute(&mut *change)
            .await?;
        }
        change.commit().await?;
        self.count.fetch_add(added, SeqCst);
        self.bytes.fetch_add(added * upload.bytes, SeqCst);
        Ok(())
    }

    fn oldest(&self, now: Timestamp) -> i64 {
        now.as_secs().saturating_sub(self.retention.as_secs()) as i64
    }

    /// The path and the size of a file that `reader` may have.
    pub async fn find(
        &self,
        hash: &str,
        reader: Option<&PublicKey>,
        now: Timestamp,
    ) -> anyhow::Result<Option<(PathBuf, u64)>> {
        let row = sqlx::query(
            "SELECT size FROM files WHERE hash = ?1 AND EXISTS (SELECT 1 FROM holds \
             WHERE hash = ?1 AND uploaded_at > ?2 AND (by_link OR pubkey = ?3))",
        )
        .bind(hash)
        .bind(self.oldest(now))
        .bind(reader.map(PublicKey::to_hex))
        .fetch_optional(&self.db)
        .await?;
        Ok(match row {
            Some(row) => Some((self.path_of(hash), row.try_get::<i64, _>(0)? as u64)),
            None => None,
        })
    }

    /// False when it was not kept for `holder`.
    pub async fn release(&self, hash: &str, holder: &PublicKey) -> anyhow::Result<bool> {
        let _turn = self.changes.lock().await;
        let released = sqlx::query("DELETE FROM holds WHERE hash = ? AND pubkey = ?")
            .bind(hash)
            .bind(holder.to_hex())
            .execute(&self.db)
            .await?;
        if released.rows_affected() == 0 {
            return Ok(false);
        }
        self.delete_released().await?;
        Ok(true)
    }

    pub async fn purge(&self, now: Timestamp) -> anyhow::Result<usize> {
        let _turn = self.changes.lock().await;
        sqlx::query("DELETE FROM holds WHERE uploaded_at <= ?")
            .bind(self.oldest(now))
            .execute(&self.db)
            .await?;
        self.delete_released().await
    }

    /// Those kept for nobody. Only with `changes` held.
    async fn delete_released(&self) -> anyhow::Result<usize> {
        let released = sqlx::query_as::<_, (String, i64)>(
            "SELECT hash, size FROM files WHERE NOT EXISTS (SELECT 1 FROM holds WHERE hash = files.hash)",
        )
        .fetch_all(&self.db)
        .await?;
        for (hash, size) in &released {
            delete_file(&self.path_of(hash)).await?;
            sqlx::query("DELETE FROM files WHERE hash = ?")
                .bind(hash)
                .execute(&self.db)
                .await?;
            self.count.fetch_sub(1, SeqCst);
            self.bytes.fetch_sub(*size as u64, SeqCst);
        }
        Ok(released.len())
    }
}

async fn delete_file(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot delete {}", path.display()))
        }
        _ => Ok(()),
    }
}
