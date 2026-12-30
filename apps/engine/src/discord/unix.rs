use anyhow::{Result, bail};
use tokio::net::UnixStream;

// Linux can also run Windows titles through Proton or Wine.
#[cfg(target_os = "linux")]
pub(super) const CATALOG_PLATFORMS: &[&str] = &["linux", "win32"];
#[cfg(target_os = "macos")]
pub(super) const CATALOG_PLATFORMS: &[&str] = &["darwin"];

pub(super) async fn connect() -> Result<UnixStream> {
    #[cfg(target_os = "linux")]
    let directories = {
        let base = clipp_protocol::runtime_dir()?;
        let root = base.parent().unwrap();
        [root.to_owned(), root.join("app/com.discordapp.Discord")]
    };
    #[cfg(target_os = "macos")]
    let directories = [std::env::temp_dir(), "/tmp".into()];
    for dir in directories {
        for index in 0..10 {
            if let Ok(stream) = UnixStream::connect(dir.join(format!("discord-ipc-{index}"))).await
                && stream.peer_cred()?.uid() == rustix::process::geteuid().as_raw()
            {
                return Ok(stream);
            }
        }
    }
    bail!("Discord unavailable")
}
