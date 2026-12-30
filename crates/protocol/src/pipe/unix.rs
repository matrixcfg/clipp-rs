use super::scope;
use crate::VERSION;
use anyhow::{Context, Result, ensure};
use rustix::process::geteuid;
use std::{
    fs::{self, File},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    time::timeout,
};

fn check_private(path: &std::path::Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == geteuid().as_raw() && meta.mode() & 0o077 == 0,
        "Expected a private runtime directory owned by the current user"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn socket_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context("Missing XDG_RUNTIME_DIR")?;
    check_private(&base)?;
    Ok(base.join(format!("clipp-rs-{}", scope()?)))
}

// Darwin sockaddr_un has a 104-byte path. The per-user temporary
// directory can already consume most of it before adding a scope.
#[cfg(target_os = "macos")]
fn socket_dir() -> Result<PathBuf> {
    Ok(darwin_directory(&scope()?))
}

#[cfg(target_os = "macos")]
fn darwin_directory(scope: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/clipp-rs-{}-{scope}", geteuid().as_raw()))
}

pub fn runtime_dir() -> Result<PathBuf> {
    let dir = socket_dir()?;
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    check_private(&dir)?;
    Ok(dir)
}

fn endpoint() -> Result<PathBuf> {
    Ok(runtime_dir()?.join(format!("engine-v{VERSION}.sock")))
}

fn same_user(stream: &UnixStream) -> bool {
    stream
        .peer_cred()
        .is_ok_and(|cred| cred.uid() == geteuid().as_raw())
}

pub(super) fn server_pid(stream: &UnixStream) -> Result<u32> {
    let pid = stream
        .peer_cred()?
        .pid()
        .context("Cannot identify recorder")?;
    Ok(u32::try_from(pid)?)
}

pub(super) async fn open() -> Result<UnixStream> {
    let socket = timeout(Duration::from_secs(1), UnixStream::connect(endpoint()?)).await??;
    ensure!(same_user(&socket), "Unexpected recorder identity");
    Ok(socket)
}

pub(super) struct Listener {
    socket: UnixListener,
    path: PathBuf,
    _lease: File,
}

impl Listener {
    pub fn bind() -> Result<Self> {
        let path = endpoint()?;
        let lease = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lease
            .try_lock()
            .context("Recorder socket is already in use")?;
        if let Ok(meta) = path.symlink_metadata() {
            ensure!(
                meta.file_type().is_socket(),
                "Unexpected recorder socket entry"
            );
            fs::remove_file(&path)?;
        }
        let socket = UnixListener::bind(&path)?;
        Ok(Self {
            socket,
            path,
            _lease: lease,
        })
    }
    pub async fn accept(&mut self) -> Result<UnixStream> {
        loop {
            let (socket, _) = self.socket.accept().await?;
            if same_user(&socket) {
                return Ok(socket);
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_peers_of_a_private_connection_have_our_uid() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let (reader, writer) = UnixStream::pair().unwrap();
        assert!(same_user(&reader));
        assert!(same_user(&writer));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn even_the_longest_scope_fits_a_darwin_socket() {
        let path = darwin_directory(&"a".repeat(40)).join(format!("engine-v{VERSION}.sock"));
        assert!(path.as_os_str().len() < 104);
    }
}
