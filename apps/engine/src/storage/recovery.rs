use super::{
    Library, checked,
    files::{
        delete_managed, media_digest, media_exists, publish_staged, recording_name,
        remove_staging_alias, valid_media_name,
    },
};
use std::{collections::HashMap, fs, io, path::Path};

impl Library {
    // Managed IDs are ASCII. A case-only rename must not turn a journaled
    // stage into an orphan, including on case-insensitive library volumes.
    // A surviving filename still protects the stage if the ID is malformed.
    pub(super) fn stage_owners(&self, id: &str) -> Result<i64, String> {
        checked(self.db.query_row(
            "SELECT count(*) FROM clips WHERE id=?1 COLLATE NOCASE
                OR filename=(?1||'.mp4') COLLATE NOCASE OR filename=(?1||'.png') COLLATE NOCASE",
            [id],
            |row| row.get(0),
        ))
    }

    // False means both names were definitely absent. Defer forgetting the
    // row until the directory scan has also ruled out case-only renames.
    pub(super) fn recover_pending(&self, media: &Path, id: &str) -> Result<bool, String> {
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
        let stages = if id.starts_with("Screenshot-") {
            self.screenshot_stages(media, id)?
        } else {
            let stage = path.with_extension("part");
            checked(media_exists(&stage, bytes))?
                .then_some(stage)
                .into_iter()
                .collect()
        };
        let published = checked(media_exists(&path, bytes))?;
        let source = match stages.as_slice() {
            [] if !published => return Ok(false),
            _ if published && digest.is_some() => &path,
            [stage] if digest.is_some() || stage == &path.with_extension("part") => stage,
            _ => return Err("Cannot identify a unique stage for this unfinished save".into()),
        };
        let actual = checked(media_digest(source, bytes))?;
        if let Some(expected) = digest {
            if actual != expected {
                return Err("Unfinished library media has changed".into());
            }
        } else {
            // A legacy journal names the private stage. Pin its bytes before
            // the first rename so even a crash here can be retried safely.
            checked(self.db.execute(
                "UPDATE clips SET media_sha256=?2 WHERE id=?1",
                rusqlite::params![id, actual],
            ))?;
        }
        if !published {
            checked(publish_staged(source, &path))?;
        } else {
            for stage in &stages {
                checked(remove_staging_alias(stage, &path))?;
            }
        }
        // FFmpeg treats the '?' in Windows verbatim paths as a pattern.
        self.finish_publish(id, &self.root.join("media").join(filename))?;
        Ok(true)
    }

    fn recovery_ids(&self, sql: &str) -> Result<Vec<String>, String> {
        let mut query = checked(self.db.prepare(sql))?;
        let mut rows = checked(query.query([]))?;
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
        for id in self.recovery_ids("SELECT id FROM clips WHERE trashed=2")? {
            if let Err(error) = self.purge(&id) {
                eprintln!("Could not finish permanent deletion for {id}: {error}");
            }
        }
        let mut missing = HashMap::new();
        for id in self.recovery_ids("SELECT id FROM clips WHERE ready=0")? {
            match self.recover_pending(&media, &id) {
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
            if (name.starts_with("Import-") || name.starts_with("Edit-"))
                && let Some(id) = name.strip_suffix(".part")
                && valid_media_name(id, &format!("{id}.mp4"))
                && self.stage_owners(id)? == 0
                && media
                    .join(format!("{id}.mp4"))
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                && let Err(error) = delete_managed(&file.path())
            {
                eprintln!("Could not clean up {name}: {error}");
            }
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
