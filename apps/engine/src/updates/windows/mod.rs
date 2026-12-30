pub(super) mod helper;
pub(super) mod installation;
mod launcher;
#[cfg(test)]
mod tests;

use super::{Preferences, manifest, write_bytes};
pub(super) const FEED: &str = "latest.json";
pub(super) const STAGED_FILE: &str = "setup.exe";
