mod edit;
mod files;
mod ingest;
mod queries;
mod recovery;
pub(crate) mod screenshot;
pub(crate) mod settings;
#[cfg(test)]
mod tests;
mod video;
pub(crate) use files::publish_new;

use anyhow::Context;
use clipp_protocol::Clip;
use files::{VerifiedMedia, delete_managed, valid_media_name};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use screenshot::Stages;
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) fn data_root() -> anyhow::Result<PathBuf> {
    let scope = clipp_protocol::scope()?;
    #[cfg(windows)]
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LocalAppData")?);
    #[cfg(target_os = "linux")]
    let base = ["XDG_DATA_HOME", "HOME"]
        .into_iter()
        .find_map(|var| {
            let path = PathBuf::from(std::env::var_os(var)?);
            if !path.is_absolute() {
                return None;
            }
            Some(if var == "HOME" {
                path.join(".local/share")
            } else {
                path
            })
        })
        .context("Set XDG_DATA_HOME or HOME to an absolute path")?;
    Ok(if scope == "app" {
        base.join("clipp-rs")
    } else {
        base.join("clipp-rs-tests").join(scope)
    })
}

pub struct Library {
    root: PathBuf,
    db: Connection,
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

#[derive(Default)]
struct PurgeBatch {
    stages: Stages,
    unconfirmed: RefCell<Vec<(String, u64)>>,
}

impl Library {
    pub fn open(root: PathBuf, ffmpeg: PathBuf, ffprobe: PathBuf) -> Result<Self, String> {
        let root = checked(std::path::absolute(root))?;
        checked(fs::create_dir_all(root.join("media")))?;
        checked(fs::create_dir_all(root.join("thumbnails")))?;
        let db = checked(Connection::open(root.join("library.sqlite3")))?;
        checked(db.busy_timeout(Duration::from_secs(3)))?;
        checked(db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS clips (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL, filename TEXT NOT NULL UNIQUE,
                 kind TEXT NOT NULL, duration_ms INTEGER NOT NULL, created_ms INTEGER NOT NULL,
                 bytes INTEGER NOT NULL, ready INTEGER NOT NULL, trashed INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS favorites (clip_id TEXT PRIMARY KEY);
             CREATE TRIGGER IF NOT EXISTS forget_favorite AFTER DELETE ON clips BEGIN
                DELETE FROM favorites WHERE clip_id=old.id;
             END;
             CREATE INDEX IF NOT EXISTS clips_listing
             ON clips (trashed, ready, created_ms DESC, id DESC);
             CREATE INDEX IF NOT EXISTS clips_stage_id ON clips(id COLLATE NOCASE);
             CREATE INDEX IF NOT EXISTS clips_stage_name ON clips(filename COLLATE NOCASE);",
        ))?;
        for (name, definition) in [
            ("source_sha256", "BLOB"),
            ("media_sha256", "BLOB"),
            ("game", "TEXT"),
            ("trashed_ms", "INTEGER"),
        ] {
            let exists: bool = checked(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('clips') WHERE name=?1)",
                [name],
                |row| row.get(0),
            ))?;
            if !exists {
                checked(db.execute(
                    &format!("ALTER TABLE clips ADD COLUMN {name} {definition}"),
                    [],
                ))?;
            }
        }
        checked(db.execute("CREATE INDEX IF NOT EXISTS clips_game ON clips (trashed, game, created_ms, id) WHERE ready=1 AND game IS NOT NULL", []))?;
        checked(db.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS clips_import_digest ON clips (source_sha256)
             WHERE source_sha256 IS NOT NULL",
            [],
        ))?;
        // Old libraries only recorded the Trash flag. Give these items a full interval.
        checked(db.execute(
            "UPDATE clips SET trashed_ms=?1 WHERE trashed=1 AND ready=1 AND trashed_ms IS NULL",
            [now_ms()],
        ))?;
        let library = Self {
            root,
            db,
            ffmpeg,
            ffprobe,
        };
        if let Err(error) = library.recover_screenshot_staging() {
            eprintln!("Could not check unfinished screenshots: {error}");
        }
        library.register_bookmark_filter()?;
        Ok(library)
    }

    pub fn open_catalog(root: PathBuf) -> Result<Self, String> {
        let root = checked(std::path::absolute(root))?;
        let db = checked(Connection::open_with_flags(
            root.join("library.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        ))?;
        checked(db.busy_timeout(Duration::from_secs(3)))?;
        let library = Self {
            root,
            db,
            ffmpeg: PathBuf::new(),
            ffprobe: PathBuf::new(),
        };
        library.register_bookmark_filter()?;
        Ok(library)
    }

    pub fn used_bytes(&self) -> Result<u64, String> {
        let (ready, pending) = self.library_bytes()?;
        Ok(ready.saturating_add(pending))
    }

    fn library_bytes(&self) -> Result<(u64, u64), String> {
        // Keep the eviction total exact. Malformed pending sizes must not
        // overflow SQLite's integer SUM and prevent the worker from starting.
        checked(self.db.query_row(
            "SELECT COALESCE(SUM(bytes) FILTER (WHERE ready=1),0),
                    TOTAL(bytes) FILTER (WHERE ready=0 AND typeof(id)='text'
                        AND typeof(media_sha256)='blob' AND length(media_sha256)=32
                        AND typeof(bytes)='integer' AND bytes>0)
             FROM clips",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?.max(0) as u64,
                    r.get::<_, f64>(1)? as u64,
                ))
            },
        ))
    }

    pub fn enforce_budget(&self, gib: u32, newest: &str) -> Result<u64, String> {
        // Report deferred saves, but never evict a recording to pay for one.
        let (mut used, pending) = self.library_bytes()?;
        let limit = u64::from(gib) * (1 << 30);
        if gib > 0 && used > limit {
            // Take one bounded pass, finishing interrupted deletions before
            // choosing new victims. Never retry a changed file in this pass.
            let ids = self.item_ids(
                "SELECT id FROM clips
                 WHERE ready=1 AND id!=?1 AND (trashed=2 OR (
                   trashed IN(0,1) AND kind IN ('clip','session','screenshot')
                   AND NOT EXISTS (SELECT 1 FROM favorites WHERE clip_id=clips.id)))
                 ORDER BY trashed DESC,created_ms,id",
                [newest],
            )?;
            let batch = PurgeBatch::default();
            for id in ids {
                if let Some(size) = self.purge_item(&id, true, &batch)? {
                    used = used.saturating_sub(size);
                    if used <= limit {
                        break;
                    }
                }
            }
            for result in self.finish_purges(batch) {
                result?;
            }
        }
        Ok(used.saturating_add(pending))
    }

    pub fn favorite(&self, id: &str, enabled: bool) -> Result<(), String> {
        let tx = checked(rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        ))?;
        let exists: bool = checked(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM clips WHERE id=?1 AND ready=1 AND trashed<2)",
            [id],
            |r| r.get(0),
        ))?;
        if !exists {
            return Err("Clip was not found".into());
        }
        let sql = if enabled {
            "INSERT OR IGNORE INTO favorites(clip_id) VALUES (?1)"
        } else {
            "DELETE FROM favorites WHERE clip_id=?1"
        };
        checked(tx.execute(sql, [id]))?;
        checked(tx.commit())
    }

    pub fn expire_trash(&self, days: u32) -> Result<bool, String> {
        self.expire_trash_at(days, now_ms())
    }

    fn expire_trash_at(&self, days: u32, now_ms: i64) -> Result<bool, String> {
        if days == 0 {
            return Ok(false);
        }
        let Some(cutoff) = now_ms.checked_sub(i64::from(days) * 86_400_000) else {
            return Ok(false);
        };
        let ids = {
            let mut query =
                checked(self.db.prepare(
                    "SELECT id FROM clips WHERE ready=1 AND trashed=1 AND trashed_ms <= ?1",
                ))?;
            let rows = checked(query.query_map([cutoff], |row| row.get::<_, String>(0)))?;
            checked(rows.collect::<rusqlite::Result<Vec<_>>>())?
        };
        if ids.is_empty() {
            return Ok(false);
        }
        self.trash_batch(clipp_protocol::TrashAction::Delete(ids))?;
        Ok(true)
    }

    pub fn trash_batch(&self, action: clipp_protocol::TrashAction) -> Result<String, String> {
        use clipp_protocol::TrashAction;
        type Operation<'a> = &'a dyn Fn(&str) -> Result<(), String>;
        let batch = PurgeBatch::default();
        let delete = |id: &str| self.purge_with(id, &batch);
        let reversible = matches!(action, TrashAction::Move(_) | TrashAction::Restore(_));
        let (ids, operation, success): (_, Operation, _) = match action {
            TrashAction::Move(ids) => (ids, &|id| self.trash(id), "Moved to Trash"),
            TrashAction::Restore(ids) => (ids, &|id| self.restore(id), "Restored from Trash"),
            TrashAction::Delete(ids) => (ids, &delete, "Deleted from Trash"),
            TrashAction::Empty => {
                let mut query = checked(
                    self.db
                        .prepare("SELECT id FROM clips WHERE ready=1 AND trashed=1"),
                )?;
                let rows = checked(query.query_map([], |row| row.get::<_, String>(0)))?;
                let ids = checked(rows.collect::<rusqlite::Result<Vec<_>>>())?;
                (ids, &delete, "Deleted from Trash")
            }
        };
        let mut failures = 0;
        let mut first_error = None;
        let mut record = |result: Result<(), String>| {
            if let Err(error) = result {
                failures += 1;
                first_error.get_or_insert(error);
            }
        };
        // Bound how long a large selection holds the writer lock against favorite edits.
        for chunk in ids.chunks(128) {
            let mut attempted = Vec::new();
            if reversible
                && chunk.len() > 1
                && let Ok(tx) = self.db.unchecked_transaction()
            {
                attempted.reserve(chunk.len());
                for id in chunk {
                    attempted.push(operation(id));
                    if tx.is_autocommit() {
                        break;
                    }
                }
                if !tx.is_autocommit() && tx.commit().is_ok() {
                    attempted.into_iter().for_each(&mut record);
                    continue;
                }
            }
            // SQLite can roll back the whole transaction on a statement or commit error.
            // Keep individual failures and retry only uncommitted writes in input order.
            let mut attempted = attempted.into_iter();
            for id in chunk {
                match attempted.next() {
                    Some(Err(error)) => record(Err(error)),
                    _ => record(operation(id)),
                }
            }
        }
        self.finish_purges(batch).for_each(record);
        if let Some(error) = first_error {
            return Err(format!("{failures} of {} failed. {error}", ids.len()));
        }
        Ok(success.into())
    }

    pub fn trash(&self, id: &str) -> Result<(), String> {
        self.set_trashed(id, true)
    }

    pub fn restore(&self, id: &str) -> Result<(), String> {
        self.set_trashed(id, false)
    }

    pub fn purge(&self, id: &str) -> Result<(), String> {
        let batch = PurgeBatch::default();
        self.purge_with(id, &batch)?;
        self.finish_purges(batch).collect()
    }

    fn purge_with(&self, id: &str, batch: &PurgeBatch) -> Result<(), String> {
        self.purge_item(id, false, batch)?
            .ok_or("Clip changed before deletion")?;
        Ok(())
    }

    // Skip known conflicts during eviction. Propagate I/O failures so a lock
    // or partial deletion never causes us to remove a second, healthy file.
    fn purge_item(&self, id: &str, evict: bool, batch: &PurgeBatch) -> Result<Option<u64>, String> {
        let (filename, bytes, trashed, digest) = checked(
            self.db
                .query_row(
                    "SELECT filename,bytes,trashed,media_sha256 FROM clips
                     WHERE id=?1 AND ready=1 AND (trashed IN(1,2) OR ?2)",
                    params![id, evict],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            queries::get_u64(row, 1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<[u8; 32]>>(3)?,
                        ))
                    },
                )
                .optional(),
        )?
        .ok_or("Only items in Trash can be permanently deleted")?;
        if !valid_media_name(id, &filename) {
            return Err("Clip has an invalid media filename".into());
        }
        let dir = self.managed_dir("media")?;
        let media = dir.join(filename);
        let thumb = self.managed_dir("thumbnails")?.join(format!("{id}.jpg"));
        let staged =
            id.starts_with("Screenshot-") || id.starts_with("Import-") || id.starts_with("Edit-");
        let verified = if staged {
            match VerifiedMedia::for_deletion(&media, bytes, digest, trashed == 2) {
                Err(e) if evict && e.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
                result => checked(result)?,
            }
        } else {
            None
        };
        let digest = digest.or_else(|| verified.as_ref().map(|output| output.digest));
        // Reserve only after verification, committing the fingerprint and
        // checking for a newly added favorite in the same statement.
        if checked(self.db.execute(
            "UPDATE clips SET trashed=2,media_sha256=?2
             WHERE id=?1 AND ready=1 AND trashed=?3 AND (NOT ?4 OR trashed=2 OR
                 NOT EXISTS (SELECT 1 FROM favorites WHERE clip_id=?1))",
            params![id, digest, trashed, evict],
        ))? == 0
        {
            return Ok(None);
        }
        let (stages, recheck) = if id.starts_with("Screenshot-") {
            self.purge_screenshot_stages(&dir, id, bytes, verified.as_ref(), &batch.stages)?
        } else if staged {
            (self.staging_paths(&dir, id, bytes, &batch.stages)?, false)
        } else {
            (Vec::new(), false)
        };
        for stage in stages {
            let output = verified
                .as_ref()
                .ok_or("Cannot verify the remaining stage")?;
            checked(output.remove_alias(&stage, &media))?;
        }
        if let Some(output) = verified {
            checked(output.delete(&media))?;
        } else if !staged {
            checked(delete_managed(&media))?;
        }
        checked(delete_managed(&thumb))?;
        if id.starts_with("Session-") || id.starts_with("Edit-") {
            checked(delete_managed(&media.with_extension("bookmarks.json")))?;
        }
        if recheck {
            batch.unconfirmed.borrow_mut().push((id.to_owned(), bytes));
        } else {
            self.retire_deletion(id, &media, bytes)?;
        }
        Ok(Some(bytes))
    }

    // Missing finals and external hard links can make a cached miss inconclusive.
    // Keep trashed=2 until a single fresh scan after all file removals rules out
    // surviving aliases, including case-only renames on sensitive filesystems.
    fn finish_purges(&self, batch: PurgeBatch) -> impl Iterator<Item = Result<(), String>> {
        let fresh = Stages::default();
        batch
            .unconfirmed
            .into_inner()
            .into_iter()
            .map(move |(id, bytes)| {
                let dir = self.managed_dir("media")?;
                if !self.screenshot_stages(&dir, &id, &fresh)?.is_empty() {
                    return Err("Cannot verify the remaining screenshot stage".into());
                }
                self.retire_deletion(&id, &dir.join(format!("{id}.png")), bytes)
            })
    }

    fn retire_deletion(&self, id: &str, media: &Path, bytes: u64) -> Result<(), String> {
        let tx = checked(self.db.unchecked_transaction())?;
        checked(tx.execute("DELETE FROM clips WHERE id=?1 AND trashed=2", [id]))?;
        // A writer may have delayed the DELETE. Keep ownership if a staging
        // name appeared while we waited, even after the PNG was removed.
        if id.starts_with("Screenshot-") {
            for ext in ["part", "part2"] {
                if checked(files::media_exists(&media.with_extension(ext), bytes))? {
                    return Err("A screenshot stage appeared during deletion".into());
                }
            }
        }
        checked(tx.commit())
    }

    fn managed_dir(&self, dir: &str) -> Result<PathBuf, String> {
        let parent = self.root.parent().ok_or("Invalid library directory")?;
        let name = self.root.file_name().ok_or("Invalid library directory")?;
        let expected = checked(fs::canonicalize(parent))?.join(name).join(dir);
        if checked(fs::canonicalize(self.root.join(dir)))? != expected {
            return Err("Library media directories must remain in the data folder".into());
        }
        Ok(expected)
    }

    fn set_trashed(&self, id: &str, trashed: bool) -> Result<(), String> {
        let mut update = checked(self.db.prepare_cached(
            "UPDATE clips SET trashed=?2,
             trashed_ms=CASE WHEN ?2 THEN COALESCE(trashed_ms,?3) END
             WHERE id=?1 AND ready=1 AND trashed<2",
        ))?;
        let updated = checked(update.execute(params![id, trashed, now_ms()]))?;
        if updated == 0 {
            return Err("Clip was not found".into());
        }
        Ok(())
    }

    fn journal(
        &self,
        clip: &Clip,
        filename: &str,
        staging: &Path,
        digest: Option<&[u8]>,
    ) -> Result<VerifiedMedia, String> {
        let output = checked(VerifiedMedia::open(staging, clip.bytes))?;
        if let Err(error) = self.insert(clip, filename, Some(&output.digest), digest) {
            // SQLite can wait for another writer while the entry is replaced.
            // Roll back only our verified video. Screenshots retry at startup.
            if !clip.id.starts_with("Screenshot-")
                && let Ok(dir) = self.managed_dir("media")
            {
                let _ = output.delete(&dir.join(format!("{}.part", clip.id)));
            }
            return Err(error);
        }
        Ok(output)
    }

    fn insert(
        &self,
        clip: &Clip,
        filename: &str,
        output: Option<&[u8; 32]>,
        digest: Option<&[u8]>,
    ) -> Result<(), String> {
        checked(self.db.execute(
            "INSERT INTO clips (id, title, filename, kind, duration_ms, created_ms, bytes, ready, source_sha256, game, media_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                clip.id,
                clip.title,
                filename,
                clip.kind,
                checked(i64::try_from(clip.duration_ms))?,
                checked(i64::try_from(clip.created_ms))?,
                checked(i64::try_from(clip.bytes))?,
                output.is_none(),
                digest,
                clip.game,
                output,
            ],
        ))?;
        Ok(())
    }

    fn publish(&self, clip: &Clip, staging: &Path, output: &VerifiedMedia) -> Result<(), String> {
        checked(output.publish(staging, &clip.path))
            .and_then(|()| self.finish_publish(&clip.id, &clip.path, output))
            .map_err(|error| format!("Save pending. The next library scan will retry it. {error}"))
    }

    fn finish_publish(&self, id: &str, path: &Path, output: &VerifiedMedia) -> Result<(), String> {
        self.try_thumbnail(id, path);
        // A catalog writer can delay this update. Check the final entry while
        // we still have the option to roll back the readiness change.
        let tx = checked(self.db.unchecked_transaction())?;
        checked(tx.execute("UPDATE clips SET ready=1 WHERE id=?1", [id]))?;
        checked(output.verify(path))?;
        checked(tx.commit())
    }

    fn has_clip(&self, id: &str) -> Result<bool, String> {
        checked(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM clips WHERE id=?1)",
            [id],
            |row| row.get(0),
        ))
    }

    fn thumbnail_path(&self, id: &str) -> PathBuf {
        self.root.join("thumbnails").join(format!("{id}.jpg"))
    }
}

fn now_ms() -> i64 {
    ingest::epoch_millis(std::time::SystemTime::now()) as i64
}

fn checked<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}
