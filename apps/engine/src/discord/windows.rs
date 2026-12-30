use anyhow::{Result, bail};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

pub(super) const CATALOG_PLATFORMS: &[&str] = &["win32"];

pub(super) async fn connect() -> Result<NamedPipeClient> {
    let me = clipp_protocol::current_user_sid()?;
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_IDENTIFICATION);
    for index in 0..10 {
        if let Ok(pipe) = options.open(format!(r"\\.\pipe\discord-ipc-{index}"))
            && clipp_protocol::verify_pipe_server(&pipe, &me).is_ok()
        {
            return Ok(pipe);
        }
    }
    bail!("Discord unavailable")
}
