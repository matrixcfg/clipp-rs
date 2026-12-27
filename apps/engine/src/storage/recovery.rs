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
    pub(super) fn has_stage_owner(&self, id: &str) -> Result<bool, String> {
        checked(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM clips WHERE id=?1 COLLATE NOCASE)",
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
        let mut staging = path.with_extension("part");
        let mut staged = checked(media_exists(&staging, bytes))?;
        if id.starts_with("Screenshot-")
            && checked(media_exists(&path.with_extension("part2"), bytes))?
        {
            if staged {
                return Err("Conflicting screenshot stages".into());
            }
            staging = path.with_extension("part2");
            staged = true;
        }
        let published = checked(media_exists(&path, bytes))?;
        if !staged && !published {
            return Ok(false);
        }
        if !staged && digest.is_none() {
            return Err("Cannot verify a legacy save with only a final file".into());
        }
        let actual = checked(media_digest(if staged { &staging } else { &path }, bytes))?;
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
            checked(publish_staged(&staging, &path))?;
        } else if staged {
            checked(remove_staging_alias(&staging, &path))?;
        }
        // FFmpeg treats the '?' in Windows verbatim paths as a pattern.
        self.finish_publish(id, &self.root.join("media").join(filename))?;
        Ok(true)
    }

    pub fn recover(&self) -> Result<(), String> {
        self.clean_share_cache();
        let media = self.managed_dir("media")?;
        let purges = {
            let mut query = checked(self.db.prepare("SELECT id FROM clips WHERE trashed=2"))?;
            let rows = checked(query.query_map([], |row| row.get::<_, String>(0)))?;
            checked(rows.collect::<rusqlite::Result<Vec<_>>>())?
        };
        for id in purges {
            if let Err(error) = self.purge(&id) {
                eprintln!("Could not finish permanent deletion for {id}: {error}");
            }
        }
        let pending = {
            let mut query = checked(self.db.prepare("SELECT id FROM clips WHERE ready=0"))?;
            let rows = checked(query.query_map([], |row| row.get::<_, String>(0)))?;
            checked(rows.collect::<rusqlite::Result<Vec<_>>>())?
        };
        let mut missing = HashMap::new();
        for id in pending {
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
                && !self.has_stage_owner(id)?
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
