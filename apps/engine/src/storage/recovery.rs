use super::{
    Library, checked,
    files::{media_exists, publish_staged, recording_name, remove_staging_alias, valid_media_name},
};
use std::{fs, io, path::Path};

fn recover_publication(path: &Path, bytes: u64) -> io::Result<bool> {
    let staging = path.with_extension("part");
    match (media_exists(&staging, bytes)?, media_exists(path, bytes)?) {
        (false, false) => return Ok(false),
        (true, false) => publish_staged(&staging, path)?,
        (true, true) => remove_staging_alias(path)?,
        (false, true) => {} // Crash after publication, before updating SQLite.
    }
    Ok(true)
}

impl Library {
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
            let mut query = checked(
                self.db
                    .prepare("SELECT id, filename, bytes FROM clips WHERE ready=0"),
            )?;
            let rows = checked(query.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    super::queries::get_u64(row, 2)?,
                ))
            }))?;
            checked(rows.collect::<rusqlite::Result<Vec<_>>>())?
        };
        for (id, filename, bytes) in pending {
            if !valid_media_name(&id, &filename) {
                return Err("An unfinished library item has an invalid media filename".into());
            }
            match recover_publication(&media.join(&filename), bytes) {
                // FFmpeg treats the '?' in Windows verbatim paths as a pattern.
                Ok(true) => self.finish_publish(&id, &self.root.join("media").join(filename))?,
                Ok(false) => {
                    checked(
                        self.db
                            .execute("DELETE FROM clips WHERE id=?1 AND ready=0", [&id]),
                    )?;
                }
                Err(error) => eprintln!("Could not publish recovered library item {id}: {error}"),
            }
        }
        for file in checked(fs::read_dir(media))? {
            let file = checked(file)?;
            if !checked(file.file_type())?.is_file() {
                continue;
            }
            let name = file.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with("Import-") || name.starts_with("Edit-"))
                && let Some(id) = name.strip_suffix(".part")
                && valid_media_name(id, &format!("{id}.mp4"))
                && !self.has_clip(id)?
                && let Err(error) = fs::remove_file(file.path())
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
        Ok(())
    }
}
