//! XDG autostart launches just the recorder. Source and test scopes never
//! modify the desktop's startup list.
use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{CWD, Mode, OFlags, RenameFlags, open, renameat_with},
    io::Errno,
};
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

const MARKER: &str = "X-Clipp-Managed=true";
const MAX_SIZE: u64 = 16_384;

fn path() -> Result<PathBuf> {
    ensure!(
        clipp_protocol::scope()? == "app",
        "Autostart is disabled in test scopes"
    );
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .filter(|p| p.is_absolute())
        .context("Missing XDG configuration directory")?;
    Ok(config.join("autostart/clipp-rs.desktop"))
}

struct Entry {
    // Keep the inode alive until commit, even if another writer unlinks it.
    file: fs::File,
    text: String,
}

impl Entry {
    fn verify(&self, backup: &Path) -> Result<()> {
        let mut bytes = vec![0; self.text.len()];
        self.file.read_exact_at(&mut bytes, 0)?;
        let pinned = self.file.metadata()?;
        let staged = backup.symlink_metadata()?;
        ensure!(
            (pinned.dev(), pinned.ino()) == (staged.dev(), staged.ino())
                && staged.len() == self.text.len() as u64
                && bytes == self.text.as_bytes(),
            "Startup entry changed during update"
        );
        Ok(())
    }
}

fn read(path: &Path) -> Result<Option<Entry>> {
    let meta = match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure!(
        meta.is_file() && meta.len() <= MAX_SIZE,
        "Unexpected autostart entry"
    );
    // A symlink or FIFO can replace the regular file before open.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = fs::File::from(open(path, flags, Mode::empty())?);
    let opened = file.metadata()?;
    ensure!(
        (meta.dev(), meta.ino()) == (opened.dev(), opened.ino()) && opened.is_file(),
        "Startup entry changed while opening it"
    );
    let mut text = String::new();
    let size = (&file).take(MAX_SIZE + 1).read_to_string(&mut text)?;
    ensure!(size as u64 <= MAX_SIZE, "Unexpected autostart entry");
    ensure!(
        text.lines().any(|line| line == MARKER),
        "This startup entry is managed outside clipp-rs"
    );
    Ok(Some(Entry { file, text }))
}

pub fn enabled() -> Option<bool> {
    let entry = read(&path().ok()?).ok()?;
    Some(entry.is_some_and(|entry| {
        !entry.text.lines().any(|line| {
            matches!(
                line.trim(),
                "Hidden=true" | "X-GNOME-Autostart-enabled=false"
            )
        })
    }))
}

// Desktop entries unescape backslashes before parsing the quoted Exec
// argument. Percent signs introduce field codes, even inside quotes.
fn quote(program: &Path) -> Result<String> {
    let path = program
        .to_str()
        .context("Autostart requires a UTF-8 executable path")?;
    ensure!(
        program.is_absolute() && !path.chars().any(char::is_control),
        "Invalid executable path"
    );
    let mut out = String::from("\"");
    for ch in path.chars() {
        match ch {
            '\\' => out.push_str(r"\\\\"),
            '"' | '$' | '\u{60}' => {
                out.push_str(r"\\");
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Ok(out)
}

pub fn set(enabled: bool) -> Result<()> {
    let path = path()?;
    if !enabled {
        return update(&path, None);
    }
    let engine = clipp_protocol::installation::engine_command()?;
    let mut command = quote(Path::new(engine.get_program()))?;
    for arg in engine.get_args() {
        ensure!(arg == "--engine", "Unexpected recorder argument");
        command.push_str(" --engine");
    }
    update(&path, Some(&command))
}

fn update(path: &Path, command: Option<&str>) -> Result<()> {
    update_from(path, read(path)?, command)
}

fn update_from(path: &Path, previous: Option<Entry>, command: Option<&str>) -> Result<()> {
    if previous.is_none() && command.is_none() {
        return Ok(());
    }
    let parent = path.parent().context("Missing startup directory")?;
    if command.is_some() {
        fs::create_dir_all(parent)?;
    }
    let stage = tempfile::Builder::new()
        .prefix(".clipp-autostart-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let next = if let Some(command) = command {
        let mut file = tempfile::NamedTempFile::new_in(&stage)?;
        writeln!(
            file,
            "[Desktop Entry]\nType=Application\nName=clipp-rs\nExec={command} --background\nTerminal=false\n{MARKER}"
        )?;
        file.as_file().sync_all()?;
        Some(file)
    } else {
        None
    };
    let Some(previous) = previous else {
        return publish(path, next);
    };

    commit(path, stage, previous, || publish(path, next))
}

fn publish(path: &Path, next: Option<tempfile::NamedTempFile>) -> Result<()> {
    if let Some(file) = next {
        // Drop the temporary file before rollback tries to remove the stage.
        move_to_public(file.path(), path)?;
    }
    Ok(())
}

// Both publication and rollback must yield to a new owner of the public name.
fn move_to_public(source: &Path, path: &Path) -> io::Result<()> {
    match renameat_with(CWD, source, CWD, path, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(error) => link_if_unsupported(source, path, error),
    }
}

fn link_if_unsupported(source: &Path, path: &Path, error: Errno) -> io::Result<()> {
    if !matches!(error, Errno::NOSYS | Errno::INVAL | Errno::NOTSUP) {
        return Err(error.into());
    }
    fs::hard_link(source, path)?;
    fs::remove_file(source)
}

fn commit(
    path: &Path,
    stage: tempfile::TempDir,
    previous: Entry,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Never let recursive TempDir cleanup discard a displaced entry.
    let stage = stage.keep();
    let backup = stage.join("previous");
    // Only the fresh private directory has a known-empty destination. Claim
    // the entry even on filesystems that lack RENAME_NOREPLACE.
    if let Err(error) = fs::rename(path, &backup) {
        drop(publish);
        let _ = fs::remove_dir(stage);
        return Err(error.into());
    }
    let finish = || -> Result<()> {
        previous.verify(&backup)?;
        publish()?;
        // Editors may still hold the old inode open across publication.
        previous.verify(&backup)?;
        fs::remove_file(&backup)?;
        Ok(())
    };
    let result = finish();
    if result.is_err()
        && let Err(restore) = move_to_public(&backup, path)
    {
        return result.with_context(|| {
            format!(
                "Could not restore the startup entry ({restore}). Preserved at {}",
                backup.display()
            )
        });
    }
    let _ = fs::remove_dir(stage);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_removes_managed_entries_and_quotes_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("autostart/clipp-rs.desktop");
        let command = quote(Path::new("/My %f App/clipp.AppImage"))?;
        assert_eq!(command, "\"/My %%f App/clipp.AppImage\"");
        assert!(quote(Path::new("/tmp/line\nbreak")).is_err());
        update(&path, None)?;
        assert!(!path.parent().unwrap().exists());
        update(&path, Some("old"))?;
        update(&path, Some(&command))?;
        assert!(
            read(&path)?
                .unwrap()
                .text
                .contains(&format!("Exec={command} --background"))
        );
        update(&path, None)?;
        assert!(!path.exists());
        fs::write(&path, "custom entry")?;
        assert!(update(&path, Some(&command)).is_err());
        assert!(update(&path, None).is_err());
        assert_eq!(fs::read_to_string(path)?, "custom entry");
        Ok(())
    }

    #[test]
    fn update_and_disable_preserve_replacements_and_in_place_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clipp-rs.desktop");
        for command in [Some("new"), None] {
            // Even a byte-identical managed replacement is someone else's write.
            for replacement in ["custom", MARKER] {
                fs::write(&path, MARKER)?;
                let previous = read(&path)?;
                fs::remove_file(&path)?;
                fs::write(&path, replacement)?;
                let inode = path.metadata()?.ino();
                assert!(update_from(&path, previous, command).is_err());
                assert_eq!(path.metadata()?.ino(), inode);
                assert_eq!(fs::read_to_string(&path)?, replacement);
            }
            fs::write(&path, format!("{MARKER}\nExec=one"))?;
            let previous = read(&path)?;
            let edited = format!("{MARKER}\nExec=two");
            fs::write(&path, &edited)?;
            assert!(update_from(&path, previous, command).is_err());
            assert_eq!(fs::read_to_string(&path)?, edited);

            let previous = read(&path)?;
            fs::remove_file(&path)?;
            assert!(update_from(&path, previous, command).is_err());
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn leaves_symlinks_and_their_targets_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clipp-rs.desktop");
        let target = dir.path().join("target");
        fs::write(&target, MARKER)?;
        for command in [Some("new"), None] {
            fs::write(&path, MARKER)?;
            let previous = read(&path)?;
            fs::remove_file(&path)?;
            std::os::unix::fs::symlink(&target, &path)?;
            assert!(update_from(&path, previous, command).is_err());
            assert!(update(&path, command).is_err());
            assert_eq!(fs::read_link(&path)?, target);
            assert_eq!(fs::read_to_string(&target)?, MARKER);
            fs::remove_file(&path)?;
        }
        std::os::unix::fs::symlink("missing", &path)?;
        assert!(update_from(&path, None, Some("new")).is_err());
        assert_eq!(fs::read_link(path)?, Path::new("missing"));
        Ok(())
    }

    #[test]
    fn failed_publication_restores_or_reports_the_preserved_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clipp-rs.desktop");
        fs::write(&path, MARKER)?;
        let previous = read(&path)?.unwrap();
        let stage = tempfile::tempdir_in(&dir)?;
        let next = tempfile::NamedTempFile::new_in(&stage)?;
        let error = commit(&path, stage, previous, || {
            publish(&dir.path().join("missing/entry"), Some(next))
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(fs::read_to_string(&path)?, MARKER);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);

        let previous = read(&path)?.unwrap();
        let stage = tempfile::tempdir_in(&dir)?;
        let backup = stage.path().join("previous");
        let next = tempfile::NamedTempFile::new_in(&stage)?;
        let error = commit(&path, stage, previous, || {
            fs::write(&path, "other writer")?;
            publish(&path, Some(next))
        })
        .unwrap_err();
        assert!(error.to_string().contains(&backup.display().to_string()));
        assert_eq!(fs::read_to_string(&path)?, "other writer");
        assert_eq!(fs::read_to_string(&backup)?, MARKER);
        Ok(())
    }

    #[test]
    fn unsupported_exclusive_rename_uses_links_without_clobbering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clipp-rs.desktop");
        let stage = tempfile::tempdir_in(&dir)?;
        let backup = stage.path().join("previous");
        for error in [Errno::NOSYS, Errno::INVAL, Errno::NOTSUP] {
            fs::write(&backup, MARKER)?;
            let inode = backup.metadata()?.ino();
            fs::write(&path, "other writer")?;
            let conflict = link_if_unsupported(&backup, &path, error).unwrap_err();
            assert_eq!(conflict.kind(), ErrorKind::AlreadyExists);
            assert_eq!(fs::read_to_string(&path)?, "other writer");
            fs::remove_file(&path)?;
            link_if_unsupported(&backup, &path, error)?;
            assert_eq!(path.metadata()?.ino(), inode);
            assert!(!backup.exists());
            update(&path, Some("new"))?;
            update(&path, None)?;
            assert!(!path.exists());
        }
        fs::write(&backup, MARKER)?;
        let denied = link_if_unsupported(&backup, &path, Errno::ACCESS).unwrap_err();
        assert_eq!(denied.kind(), ErrorKind::PermissionDenied);
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(&backup)?, MARKER);
        Ok(())
    }

    #[test]
    fn preserves_edits_through_a_handle_open_before_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clipp-rs.desktop");
        fs::write(&path, MARKER)?;
        let previous = read(&path)?.unwrap();
        let mut editor = fs::File::options().append(true).open(&path)?;
        let stage = tempfile::tempdir_in(&dir)?;
        let backup = stage.path().join("previous");
        let error = commit(&path, stage, previous, || {
            fs::write(&path, "new entry")?;
            editor.write_all(b"\nHidden=true")?;
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains(&backup.display().to_string()));
        assert_eq!(fs::read_to_string(&path)?, "new entry");
        assert_eq!(
            fs::read_to_string(&backup)?,
            format!("{MARKER}\nHidden=true")
        );
        Ok(())
    }
}
