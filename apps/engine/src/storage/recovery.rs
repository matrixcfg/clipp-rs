use super::{
    Library, checked,
    files::{VerifiedMedia, media_exists, recording_name, valid_media_name},
    screenshot::Stages,
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

// Give bundled SQLite a separate index lookup for each name. UNION counts
// a row that matches both its id and filename only once.
pub(super) const STAGE_OWNERS: &str = "SELECT count(*) FROM (
        SELECT rowid FROM clips WHERE id=?1 COLLATE NOCASE
        UNION SELECT rowid FROM clips WHERE filename=(?1||'.mp4') COLLATE NOCASE
        UNION SELECT rowid FROM clips WHERE filename=(?1||'.png') COLLATE NOCASE
    )";

impl Library {
    // Managed IDs are ASCII. A case-only rename must not turn a journaled
    // stage into an orphan, including on case-insensitive library volumes.
    // A surviving filename still protects the stage if the ID is malformed.
    pub(super) fn stage_owners(&self, id: &str) -> Result<i64, String> {
        let mut query = checked(self.db.prepare_cached(STAGE_OWNERS))?;
        checked(query.query_row([id], |row| row.get(0)))
    }

    pub(super) fn staging_paths(
        &self,
        media: &Path,
        id: &str,
        bytes: u64,
        cache: &Stages,
    ) -> Result<Vec<PathBuf>, String> {
        if id.starts_with("Screenshot-") {
            return self.screenshot_stages(media, id, cache);
        }
        let stage = media.join(format!("{id}.part"));
        if checked(media_exists(&stage, bytes))? {
            Ok(vec![stage])
        } else {
            Ok(Vec::new())
        }
    }

    // False means both names were definitely absent. Defer forgetting the
    // row until the directory scan has also ruled out case-only renames.
    pub(super) fn recover_pending(
        &self,
        media: &Path,
        id: &str,
        cache: &Stages,
    ) -> Result<bool, String> {
        let (filename, bytes, digest) = checked(self.db.query_row(
            "SELECT filename,bytes,media_sha256 FROM clips WHERE id=?1 AND ready=0 AND trashed=0",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    super::queries::get_u64(row, 1)?,
                    row.get::<_, Option<[u8; 32]>>(2)?,
                ))
            },
        ))?;
        if !valid_media_name(id, &filename) {
            return Err("An unfinished library item has an invalid media filename".into());
        }
        let path = media.join(&filename);
        let stages = self.staging_paths(media, id, bytes, cache)?;
        let published = checked(media_exists(&path, bytes))?;
        let source = match stages.as_slice() {
            [] if !published => return Ok(false),
            _ if published && digest.is_some() => &path,
            [stage] if digest.is_some() || stage == &path.with_extension("part") => stage,
            _ => return Err("Cannot identify a unique stage for this unfinished save".into()),
        };
        let output = checked(VerifiedMedia::open(source, bytes))?;
        if let Some(expected) = digest {
            if output.digest != expected {
                return Err("Unfinished library media has changed".into());
            }
        } else {
            // A legacy journal names the private stage. Pin its bytes before
            // the first rename so even a crash here can be retried safely.
            checked(self.db.execute(
                "UPDATE clips SET media_sha256=?2 WHERE id=?1",
                rusqlite::params![id, output.digest],
            ))?;
        }
        if !published {
            checked(output.publish(source, &path))?;
        } else {
            for stage in &stages {
                checked(output.remove_alias(stage, &path))?;
            }
        }
        // FFmpeg treats the '?' in Windows verbatim paths as a pattern.
        self.finish_publish(id, &self.root.join("media").join(filename), &output)?;
        Ok(true)
    }

    pub(super) fn item_ids(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<String>, String> {
        let mut query = checked(self.db.prepare(sql))?;
        let mut rows = checked(query.query(params))?;
        let mut ids = Vec::new();
        while let Some(row) = checked(rows.next())? {
            // Skip an unreadable ID without suppressing database I/O errors.
            if let Ok(id) = checked(row.get_ref(0))?.as_str() {
                ids.push(id.to_owned());
            }
        }
        Ok(ids)
    }

    pub fn recover(&self) -> Result<(), String> {
        self.clean_share_cache();
        let media = self.managed_dir("media")?;
        let batch = super::PurgeBatch::default();
        for id in self.item_ids("SELECT id FROM clips WHERE trashed=2", [])? {
            if let Err(error) = self.purge_with(&id, &batch) {
                eprintln!("Could not finish permanent deletion for {id}: {error}");
            }
        }
        for result in self.finish_purges(batch) {
            if let Err(error) = result {
                eprintln!("Could not finish screenshot deletion: {error}");
            }
        }
        let cache = Stages::default();
        let mut missing = HashMap::new();
        for id in self.item_ids("SELECT id FROM clips WHERE ready=0", [])? {
            match self.recover_pending(&media, &id, &cache) {
                Ok(true) => (),
                Ok(false) => {
                    missing.insert(id.to_ascii_lowercase(), id);
                }
                Err(error) => eprintln!("Could not publish recovered library item {id}: {error}"),
            }
        }
        for file in checked(fs::read_dir(&media))? {
            let file = checked(file)?;
            let name = file.file_name();
            let name = name.to_string_lossy();
            if !missing.is_empty()
                && let Some((id, _)) = name.rsplit_once('.')
            {
                missing.remove(&id.to_ascii_lowercase());
            }
            if !checked(file.file_type())?.is_file() {
                continue;
            }
            // An unjournaled .part may be a replacement that arrived during
            // rollback. Only the original job can prove ownership for cleanup.
            if let Some((id, kind)) = recording_name(&name)
                && !self.has_clip(id)?
                && let Err(error) = self.ingest_recording(&file.path(), kind)
            {
                eprintln!("Could not recover {name}: {error}");
            }
        }
        for id in missing.into_values() {
            checked(
                self.db
                    .execute("DELETE FROM clips WHERE id=?1 AND ready=0", [id]),
            )?;
        }
        Ok(())
    }
}
