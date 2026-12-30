use super::{Library, checked, files::valid_media_name};
use clipp_protocol::{Clip, media::read_limited};
use rusqlite::{OptionalExtension, Row, params};
use serde::Deserialize;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

const COLUMNS: &str = "id, title, filename, kind, duration_ms, created_ms, bytes, trashed, game, EXISTS(SELECT 1 FROM favorites WHERE clip_id=clips.id)";
pub(super) const MAX_RETURNED_BOOKMARKS: usize = 4096;

impl Library {
    // Recovery must distinguish an intentional empty edit from a sidecar
    // that the catalog would silently discard or truncate.
    pub(crate) fn verify_bookmarks(path: &Path, duration_ms: u64) -> anyhow::Result<()> {
        let bytes = clipp_protocol::media::read_limited(
            File::open(path)?,
            MAX_RETURNED_BOOKMARKS * 21 + 1024,
        )?;
        let Bookmarks { timestamps_ms } = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            (!timestamps_ms.is_empty() || bytes.trim_ascii_start().starts_with(b"{"))
                && timestamps_ms.len() <= MAX_RETURNED_BOOKMARKS
                && timestamps_ms.iter().all(|&time| time <= duration_ms),
            "Cannot read all confirmed recording bookmarks"
        );
        Ok(())
    }

    pub(super) fn register_bookmark_filter(&self) -> Result<(), String> {
        let media = self.root.join("media");
        checked(self.db.create_scalar_function(
            "clipp_unmarked",
            3,
            rusqlite::functions::FunctionFlags::SQLITE_DIRECTONLY,
            move |ctx| {
                let id: String = ctx.get(0)?;
                let file: String = ctx.get(1)?;
                let ms: i64 = ctx.get(2)?;
                Ok(valid_media_name(&id, &file)
                    && read_bookmarks(&media.join(file), ms.max(0) as u64)
                        .is_ok_and(|marks| marks.is_empty()))
            },
        ))
    }

    pub fn latest_clip(&self) -> Result<Option<PathBuf>, String> {
        // Validate the directory but keep the same playback path as detail() on Windows.
        self.managed_dir("media")?;
        let media = self.root.join("media");
        let mut query = checked(self.db.prepare(
            "SELECT id, filename FROM clips WHERE trashed=0 AND ready=1 AND kind='clip'
             ORDER BY created_ms DESC, id DESC",
        ))?;
        let mut rows = checked(query.query([]))?;
        while let Some(row) = checked(rows.next())? {
            let id: String = checked(row.get(0))?;
            let filename: String = checked(row.get(1))?;
            if valid_media_name(&id, &filename)
                && (id.starts_with("Clip-") || id.starts_with("Edit-"))
            {
                let path = media.join(filename);
                if path.symlink_metadata().is_ok_and(|entry| entry.is_file()) {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    pub fn list(&self, trashed: bool, offset: u32, limit: u32) -> Result<Vec<Clip>, String> {
        let mut query = checked(self.db.prepare(&format!(
            "SELECT {COLUMNS} FROM clips WHERE ready=1 AND trashed BETWEEN ?1 AND ?2 AND kind!='screenshot'
             ORDER BY created_ms DESC, id DESC LIMIT ?3 OFFSET ?4"
        )))?;
        let highest_state = if trashed { 2 } else { 0 };
        let rows = checked(
            query.query_map(params![trashed, highest_state, limit, offset], |row| {
                self.clip(row, false)
            }),
        )?;
        checked(rows.collect())
    }

    pub fn browse(
        &self,
        trashed: bool,
        offset: u32,
        limit: u32,
        query: &str,
        (kind, games): (&str, &[String]),
        (oldest, largest): (bool, bool),
    ) -> Result<clipp_protocol::Page, String> {
        if !(1..=64).contains(&limit)
            || query.len() > 256
            || games.len() > clipp_protocol::MAX_FILTER_GAMES
            || games.iter().any(|name| name.is_empty() || name.len() > 256)
            || !matches!(
                kind,
                "" | "session"
                    | "clip"
                    | "import"
                    | "screenshot"
                    | "all_media"
                    | "favorites"
                    | "unmarked_sessions"
            )
        {
            return Err("Invalid library query".into());
        }
        // The original Browse and List responses contain videos understood by v1 dashboards.
        let filter = "ready=1 AND trashed BETWEEN ?1 AND ?2
                      AND (?3='all_media' OR (?3='unmarked_sessions' AND kind='session' AND clipp_unmarked(id,filename,duration_ms)) OR (?3='favorites' AND EXISTS(SELECT 1 FROM favorites WHERE clip_id=clips.id)) OR kind=?3 OR (?3='' AND kind!='screenshot'))
                      AND (?4='' OR instr(lower(title),lower(?4))>0)
                      AND (?5='[]' OR game IN (SELECT value FROM json_each(?5)))";
        let selected = checked(serde_json::to_string(games))?;
        let end = if trashed { 2 } else { 0 };
        let tx = checked(self.db.unchecked_transaction())?;
        let total: i64 = checked(tx.query_row(
            &format!("SELECT COUNT(*) FROM clips WHERE {filter}"),
            params![trashed, end, kind, query, selected],
            |row| row.get(0),
        ))?;
        let order = if largest {
            "bytes DESC, created_ms DESC,id DESC"
        } else if oldest {
            "created_ms ASC,id ASC"
        } else {
            "created_ms DESC,id DESC"
        };
        let clips = {
            let mut rows = checked(tx.prepare(&format!(
                "SELECT {COLUMNS} FROM clips WHERE {filter} ORDER BY {order} LIMIT ?6 OFFSET ?7"
            )))?;
            let found = checked(rows.query_map(
                params![trashed, end, kind, query, selected, limit, offset],
                |row| self.clip(row, false),
            ))?;
            checked(found.collect())?
        };
        let games = self.game_names(trashed, "")?;
        checked(tx.commit())?;
        Ok(clipp_protocol::Page {
            clips,
            total: total as u64,
            games,
        })
    }

    pub fn games(
        &self,
        query: &str,
        offset: u32,
        limit: u32,
    ) -> Result<(u64, Vec<clipp_protocol::GameSummary>), String> {
        if query.len() > 256 || !(1..=64).contains(&limit) {
            return Err("Invalid games query".into());
        }
        // Group once in a single snapshot. The left join keeps the total for empty pages.
        // Pin thumbnail lookups to clips_game to avoid scanning clips_listing for each game.
        let mut stmt = checked(self.db.prepare_cached(
            "WITH counts AS MATERIALIZED (
                 SELECT game, COUNT(*) AS videos FROM clips
                 WHERE ready=1 AND trashed=0 AND game IS NOT NULL AND game!=''
                   AND (?1='' OR instr(lower(game), lower(?1))>0) AND kind!='screenshot'
                 GROUP BY game
             ), page AS (
                 SELECT game, videos FROM counts
                 ORDER BY game COLLATE NOCASE, game LIMIT ?2 OFFSET ?3
             )
             SELECT total, page.game, page.videos,
                    (SELECT id FROM clips INDEXED BY clips_game
                     WHERE ready=1 AND trashed=0 AND game=page.game AND kind!='screenshot'
                     ORDER BY created_ms DESC, id DESC LIMIT 1)
             FROM (SELECT COUNT(*) AS total FROM counts)
             LEFT JOIN page ON TRUE
             ORDER BY page.game COLLATE NOCASE, page.game",
        ))?;
        let mut rows = checked(stmt.query(params![query, limit, offset]))?;
        let mut games = Vec::new();
        let mut total = 0;
        while let Some(row) = checked(rows.next())? {
            total = checked(get_u64(row, 0))?;
            let Some(name) = checked(row.get::<_, Option<String>>(1))? else {
                break;
            };
            let icon = crate::capture::games::icon_path(&self.root, &name);
            let thumbnail = self.thumbnail_path(&checked(row.get::<_, String>(3))?);
            games.push(clipp_protocol::GameSummary {
                name,
                count: checked(get_u64(row, 2))?,
                icon: icon.is_file().then_some(icon),
                thumbnail: thumbnail.is_file().then_some(thumbnail),
            });
        }
        Ok((total, games))
    }

    pub fn game_names(&self, trashed: bool, after: &str) -> Result<Vec<String>, String> {
        if after.len() > 256 {
            return Err("Invalid game filter".into());
        }
        let mut query = checked(self.db.prepare(
            "SELECT DISTINCT game FROM clips WHERE ready=1 AND trashed BETWEEN ?1 AND ?2
             AND game > ?3 ORDER BY game LIMIT ?4",
        ))?;
        let rows = checked(query.query_map(
            params![
                trashed,
                if trashed { 2 } else { 0 },
                after,
                clipp_protocol::GAME_PAGE_SIZE as i64
            ],
            |row| row.get(0),
        ))?;
        checked(rows.collect())
    }
    pub fn detail(&self, id: &str) -> Result<Clip, String> {
        checked(
            self.db
                .query_row(
                    &format!("SELECT {COLUMNS} FROM clips WHERE id=?1 AND ready=1 AND trashed<2"),
                    [id],
                    |row| self.clip(row, true),
                )
                .optional(),
        )?
        .ok_or_else(|| "Clip was not found".into())
    }

    fn clip(&self, row: &Row<'_>, with_bookmarks: bool) -> rusqlite::Result<Clip> {
        let id: String = row.get(0)?;
        let filename: String = row.get(2)?;
        if !valid_media_name(&id, &filename) {
            return Err(rusqlite::Error::InvalidPath(filename.into()));
        }
        let thumbnail = self.thumbnail_path(&id);
        let path = self.root.join("media").join(filename);
        let kind: String = row.get(3)?;
        let duration_ms = get_u64(row, 4)?;
        let bookmarks_ms = if with_bookmarks && (kind == "session" || id.starts_with("Edit-")) {
            read_bookmarks(&path, duration_ms).unwrap_or_default()
        } else {
            Vec::new()
        };
        let game: Option<String> = row.get(8)?;
        let game_icon = game
            .as_ref()
            .map(|name| crate::capture::games::icon_path(&self.root, name))
            .filter(|p| p.is_file());
        Ok(Clip {
            favorite: row.get(9)?,
            id,
            title: row.get(1)?,
            path,
            thumbnail: thumbnail.is_file().then_some(thumbnail),
            kind,
            duration_ms,
            created_ms: get_u64(row, 5)?,
            bytes: get_u64(row, 6)?,
            trashed: row.get::<_, i64>(7)? != 0,
            bookmarks_ms,
            game,
            game_icon,
        })
    }
}

#[derive(Deserialize)]
struct Bookmarks {
    timestamps_ms: Vec<u64>,
}

fn read_bookmarks(video: &Path, duration_ms: u64) -> io::Result<Vec<u64>> {
    const LIMIT: usize = MAX_RETURNED_BOOKMARKS * 21 + 1024;
    let path = video.with_extension("bookmarks.json");
    let file = File::open(&path);
    // A dangling link or an unavailable media directory can also return NotFound.
    let missing = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    if file.as_ref().is_err_and(missing)
        && path.symlink_metadata().as_ref().is_err_and(missing)
        && path.parent().is_some_and(Path::is_dir)
    {
        return Ok(Vec::new());
    }
    let bytes = read_limited(file?, LIMIT)?;
    let Bookmarks { mut timestamps_ms } = serde_json::from_slice(&bytes)?;
    timestamps_ms.retain(|&time| time <= duration_ms);
    timestamps_ms.truncate(MAX_RETURNED_BOOKMARKS);
    // Serde accepts positional arrays too. Preserve usable marks for playback,
    // but only an object with timestamps_ms can establish an empty list.
    if timestamps_ms.is_empty() && !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(timestamps_ms)
}

pub(super) fn get_u64(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    value
        .try_into()
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}
