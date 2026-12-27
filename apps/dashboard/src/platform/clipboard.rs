pub(crate) use super::native::clipboard::sequence;
use super::native::clipboard::write;
use std::path::Path;

pub(super) enum Content<'a> {
    File(&'a Path),
    Text(&'a str),
}

impl Content<'_> {
    pub(super) fn set(self, data: arboard::Set<'_>) -> bool {
        match self {
            Self::File(path) => data.file_list(&[path]),
            Self::Text(text) => data.text(text),
        }
        .is_ok()
    }
}

pub fn file(path: &Path) -> bool {
    path.is_file() && write(Content::File(path))
}

pub fn text(text: &str) -> bool {
    write(Content::Text(text))
}
