#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn data_root() -> anyhow::Result<PathBuf> {
    let scope = clipp_protocol::scope()?;
    let base = platform::data_dir()?;
    Ok(if scope == "app" {
        base.join("clipp-rs")
    } else {
        base.join("clipp-rs-tests").join(scope)
    })
}

pub(super) fn recording_name(filename: &str) -> Option<(&str, &str)> {
    let id = filename.strip_suffix(".mp4")?;
    if !valid_media_name(id, filename) {
        return None;
    }
    let (prefix, _) = id.split_once('-')?;
    match prefix {
        "Clip" => Some((id, "clip")),
        "Session" => Some((id, "session")),
        _ => None,
    }
}

pub(super) fn valid_media_name(id: &str, filename: &str) -> bool {
    let Some((prefix, token)) = id.split_once('-') else {
        return false;
    };
    let extension = match prefix {
        "Clip" | "Session" | "Import" | "Edit" => ".mp4",
        "Screenshot" => ".png",
        _ => return false,
    };
    filename.strip_suffix(extension) == Some(id)
        && token.len() <= 64
        && token.split('-').all(|segment| {
            !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

pub(super) fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos:x}-{:x}-{:x}",
        std::process::id(),
        FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn export_conflict(path: &Path) -> Option<io::Error> {
    path.symlink_metadata().ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, MAX_PATH};

        // MoveFileExW can reject long names and alternate streams even when
        // the metadata lookup succeeds. Let it report the actual path error.
        if path.as_os_str().encode_wide().count() >= MAX_PATH as usize
            || path.file_name()?.as_encoded_bytes().contains(&b':')
        {
            return None;
        }
        Some(io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32))
    }
    #[cfg(unix)]
    {
        Some(rustix::io::Errno::EXIST.into())
    }
}

pub(super) fn copy_new(source: &Path, target: &Path, export_to: Option<&Path>) -> io::Result<()> {
    copy_open(&mut File::open(source)?, target, export_to)
}

pub(super) fn copy_open(
    source: &mut File,
    target: &Path,
    export_to: Option<&Path>,
) -> io::Result<()> {
    let mut target_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    // Keep source and staging errors first. A name can be taken while the export
    // waits in the queue, or later during the copy, so publish_new still decides.
    let result = if let Some(error) = export_to.and_then(export_conflict)
        && source.metadata().is_ok_and(|meta| meta.is_file())
    {
        Err(error)
    } else {
        io::copy(source, &mut target_file).and_then(|_| target_file.sync_all())
    };
    if result.is_err() {
        drop(target_file);
        let _ = fs::remove_file(target);
    }
    result.map(|_| ())
}

pub(super) fn sync_staging(path: &Path) -> io::Result<()> {
    File::options().write(true).open(path)?.sync_all()
}

pub(super) fn open_import_source(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

// A directory, symlink or changed file is a conflict, never evidence that
// the journaled media has disappeared.
pub(super) fn media_exists(path: &Path, bytes: u64) -> io::Result<bool> {
    let Some(meta) = media_file(path)? else {
        return Ok(false);
    };
    if meta.len() != bytes {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Library media changed size",
        ));
    }
    Ok(true)
}

// Pin the file we hashed across database waits. A path can name a different
// file by the time the journal write completes, even if its length matches.
pub(super) struct VerifiedMedia {
    file: File,
    #[cfg(unix)]
    metadata: fs::Metadata,
    pub digest: [u8; 32],
}

// Compare the link set across the last shared scan without keeping a file
// descriptor per screenshot. A rename can change it without changing nlink.
#[derive(PartialEq, Eq)]
pub(super) struct LinkState {
    pub count: u64,
    #[cfg(unix)]
    stamp: (u64, u64, i64, i64),
    #[cfg(windows)]
    stamp: (u32, u32, u32, i64),
}

impl VerifiedMedia {
    fn options() -> OpenOptions {
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
            };
            options
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        }
        options
    }

    // Keep the exclusive create handle for rollback. Reopening the name
    // after writing could pin another file that has already replaced it.
    pub(super) fn create_sidecar(path: &Path, data: &[u8]) -> io::Result<Self> {
        Self::stage_sidecar(path, data, io::Write::write_all)
    }

    fn stage_sidecar(
        path: &Path,
        data: &[u8],
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> io::Result<Self> {
        let stage = path.with_extension("part");
        let mut file = Self::options().write(true).create_new(true).open(&stage)?;
        let written = write(&mut file, data).and_then(|()| file.sync_all());
        // Even a partial write needs the original handle for safe cleanup.
        let sidecar = Self {
            #[cfg(unix)]
            metadata: file.metadata()?,
            file,
            digest: Sha256::digest(data).into(),
        };
        written
            .and_then(|()| sidecar.publish(&stage, path))
            .inspect_err(|_| {
                let _ = sidecar.delete(&stage);
            })?;
        Ok(sidecar)
    }

    pub(super) fn open(path: &Path, bytes: u64) -> io::Result<Self> {
        let mut file = Self::options().open(path)?;
        let meta = file.metadata()?;
        check_media_file(&meta)?;
        let mut hash = Sha256::new();
        if bytes == 0 || meta.len() != bytes || io::copy(&mut file, &mut hash)? != bytes {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Library media is empty or changed size",
            ));
        }
        Ok(Self {
            file,
            #[cfg(unix)]
            metadata: meta,
            digest: hash.finalize().into(),
        })
    }

    pub(super) fn verify(&self, path: &Path) -> io::Result<()> {
        #[cfg(windows)]
        let unchanged = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            };
            let current = File::options()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            identity(&current)? == identity(&self.file)?
        };
        #[cfg(unix)]
        let unchanged = {
            use std::os::unix::fs::MetadataExt;
            let meta = &self.metadata;
            let current = self.file.metadata()?;
            (current.len(), current.mtime(), current.mtime_nsec())
                == (meta.len(), meta.mtime(), meta.mtime_nsec())
                && media_file(path)?
                    .is_some_and(|entry| (entry.dev(), entry.ino()) == (meta.dev(), meta.ino()))
        };
        if !unchanged {
            return Err(io::Error::other("Library media changed after verification"));
        }
        Ok(())
    }

    // A legacy ready item can pin its file on the initial request, never on a
    // retry after the original file may already have been deleted.
    pub(super) fn for_deletion(
        path: &Path,
        bytes: u64,
        digest: Option<[u8; 32]>,
        retry: bool,
    ) -> io::Result<Option<Self>> {
        if !media_exists(path, bytes)? {
            return Ok(None);
        }
        if retry && digest.is_none() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Cannot verify a pending deletion",
            ));
        }
        let output = Self::open(path, bytes)?;
        if digest.is_some_and(|expected| output.digest != expected) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Library media changed before deletion",
            ));
        }
        Ok(Some(output))
    }

    pub(super) fn delete(&self, path: &Path) -> io::Result<()> {
        delete_entry(path, None, Some(self))
    }

    pub(super) fn snapshot(path: &Path) -> io::Result<Option<LinkState>> {
        match Self::options().open(path) {
            Ok(file) => Self::link_state(&file).map(Some),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn links(&self) -> io::Result<LinkState> {
        Self::link_state(&self.file)
    }

    #[cfg(unix)]
    fn link_state(file: &File) -> io::Result<LinkState> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok(LinkState {
            count: meta.nlink(),
            stamp: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(windows)]
    fn link_state(file: &File) -> io::Result<LinkState> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
            GetFileInformationByHandleEx,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: The handle stays open and both buffers match their information class.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
            || (info.nNumberOfLinks > 1
                && unsafe {
                    GetFileInformationByHandleEx(
                        file.as_raw_handle(),
                        FileBasicInfo,
                        (&mut basic as *mut FILE_BASIC_INFO).cast(),
                        size_of_val(&basic) as u32,
                    )
                } == 0)
        {
            return Err(io::Error::last_os_error());
        }
        Ok(LinkState {
            count: u64::from(info.nNumberOfLinks),
            stamp: (
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
                basic.ChangeTime,
            ),
        })
    }

    pub(super) fn remove_alias(&self, staging: &Path, media: &Path) -> io::Result<()> {
        delete_entry(staging, Some(media), Some(self))
    }

    pub(super) fn publish(&self, staging: &Path, media: &Path) -> io::Result<()> {
        self.verify(staging)?;
        #[cfg(windows)]
        return publish_new(staging, media);
        #[cfg(unix)]
        on_unsupported(rename_exclusive(staging, media), || {
            fs::hard_link(staging, media)?;
            self.remove_alias(staging, media)
        })
    }
}

fn media_file(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    check_media_file(&meta)?;
    Ok(Some(meta))
}

fn check_media_file(meta: &fs::Metadata) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "Unexpected media reparse point",
            ));
        }
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Expected a regular media file",
        ));
    }
    Ok(())
}

pub(super) fn delete_managed(path: &Path) -> io::Result<()> {
    delete_entry(path, None, None)
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    check_media_file(&file.metadata()?)?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: The file stays open and the output buffer matches FileIdInfo.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[cfg(windows)]
fn delete_entry(
    path: &Path,
    alias_of: Option<&Path>,
    verified: Option<&VerifiedMedia>,
) -> io::Result<()> {
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::*;

    let file = match File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound && verified.is_none() => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Some(expected) = verified
        && identity(&file)? != identity(&expected.file)?
    {
        return Err(io::Error::other("Library media changed before deletion"));
    }
    if let Some(media) = alias_of {
        let target = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(media)?;
        if identity(&file)? != identity(&target)? {
            return Err(io::Error::other("Conflicting staged media"));
        }
    }
    // Verify the exact entry on the handle that will perform deletion.
    let mut name = vec![0_u16; 32768];
    let n = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            name.as_mut_ptr(),
            name.len() as u32,
            0,
        )
    };
    if n == 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize >= name.len() || Path::new(&OsString::from_wide(&name[..n as usize])) != path {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Media entry resolved outside the library",
        ));
    }
    let information = FILE_DISPOSITION_INFO { DeleteFile: true };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&information as *const FILE_DISPOSITION_INFO).cast(),
            size_of_val(&information) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn delete_entry(
    path: &Path,
    alias_of: Option<&Path>,
    verified: Option<&VerifiedMedia>,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if let Some(media) = alias_of {
        let stage = media_file(path)?.ok_or(ErrorKind::NotFound)?;
        if !media_file(media)?
            .is_some_and(|file| (stage.dev(), stage.ino()) == (file.dev(), file.ino()))
        {
            return Err(io::Error::other("Conflicting staged media"));
        }
    }
    if let Some(expected) = verified {
        expected.verify(path)?;
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound && verified.is_none() => Ok(()),
        result => result,
    }
}

#[cfg(windows)]
pub(crate) fn publish_new(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let source: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain([0]).collect();
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn rename_exclusive(source: &Path, target: &Path) -> rustix::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, target, RenameFlags::NOREPLACE)
}

#[cfg(unix)]
pub(crate) fn on_unsupported(
    result: rustix::io::Result<()>,
    fallback: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use rustix::io::Errno;
    match result {
        Ok(()) => Ok(()),
        // Never retry conflicts, permission failures or I/O errors.
        Err(e) if [Errno::NOSYS, Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&e) => {
            fallback()
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
pub(crate) fn publish_new(source: &Path, target: &Path) -> io::Result<()> {
    on_unsupported(rename_exclusive(source, target), || {
        fs::hard_link(source, target)?;
        let _ = fs::remove_file(source);
        Ok(())
    })
}

#[cfg(test)]
mod sidecar_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn failed_bookmark_write_leaves_no_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().canonicalize().unwrap();
        let path = media.join("Edit-a.bookmarks.json");
        let result = VerifiedMedia::stage_sidecar(&path, b"{}", |file, data| {
            file.write_all(&data[..1])?;
            assert!(!path.try_exists()?);
            Err(ErrorKind::StorageFull.into())
        });
        assert_eq!(result.err().unwrap().kind(), ErrorKind::StorageFull);
        assert!(!path.try_exists().unwrap());
        assert!(fs::read_dir(media).unwrap().next().is_none());
    }

    #[test]
    fn bookmark_publication_preserves_a_conflicting_destination() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().canonicalize().unwrap();
        let path = media.join("Edit-a.bookmarks.json");
        fs::write(&path, b"saved").unwrap();
        let result = VerifiedMedia::create_sidecar(&path, b"{}");
        assert_eq!(result.err().unwrap().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"saved");
        assert!(!path.with_extension("part").try_exists().unwrap());
    }

    #[test]
    fn bookmark_publication_does_not_move_or_delete_a_replaced_stage() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().canonicalize().unwrap();
        let path = media.join("Edit-a.bookmarks.json");
        let stage = path.with_extension("part");
        let result = VerifiedMedia::stage_sidecar(&path, b"{}", |file, data| {
            file.write_all(data)?;
            fs::rename(&stage, stage.with_extension("old"))?;
            fs::write(&stage, b"[]")
        });
        assert!(result.is_err());
        assert!(!path.try_exists().unwrap());
        assert_eq!(fs::read(stage).unwrap(), b"[]");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rustix::io::Errno;

    #[test]
    fn exclusive_rename_does_not_need_links_or_replace_a_late_winner() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let target = dir.path().join("target");
        fs::write(&stage, b"saved").unwrap();
        on_unsupported(rename_exclusive(&stage, &target), || {
            panic!("exclusive rename should not need a hard link")
        })
        .unwrap();
        assert!(!stage.exists());
        fs::write(&stage, b"next").unwrap();
        assert!(publish_new(&stage, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"saved");
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        assert!(
            VerifiedMedia::open(&stage, 4)
                .unwrap()
                .publish(&stage, &target)
                .is_err()
        );
        fs::remove_dir(&target).unwrap();
        std::os::unix::fs::symlink("missing", &target).unwrap();
        assert!(publish_new(&stage, &target).is_err());
        assert!(target.is_symlink());
        assert_eq!(fs::read(&stage).unwrap(), b"next");
    }

    #[test]
    fn only_unsupported_renames_fall_back_to_an_exclusive_link() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let target = dir.path().join("target");
        fs::write(&stage, b"saved").unwrap();
        let link = || fs::hard_link(&stage, &target);
        for error in [Errno::ACCESS, Errno::EXIST, Errno::IO, Errno::XDEV] {
            assert!(on_unsupported(Err(error), link).is_err());
            assert!(!target.exists());
        }
        on_unsupported(Err(Errno::NOTSUP), link).unwrap();
        fs::remove_file(&stage).unwrap();
        fs::write(&stage, b"other").unwrap();
        assert!(on_unsupported(Err(Errno::NOSYS), link).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"saved");
        assert_eq!(fs::read(&stage).unwrap(), b"other");
    }
}
