//! Compare the actual seek index of flat MP4 exports. Packet hashes omit
//! keyframe flags, and demuxers can infer or repair them from the samples.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
};

struct Movie {
    file: File,
    boxes_left: usize,
}

impl Movie {
    // Walk only direct children. Skip media data and unrelated metadata by
    // length, never searching payload bytes for a plausible box signature.
    fn children(&mut self, parent: Range<u64>, kind: &[u8; 4]) -> Result<Vec<Range<u64>>> {
        let mut found = Vec::new();
        let mut pos = parent.start;
        while pos < parent.end {
            let remaining = parent.end - pos;
            ensure!(
                remaining >= 8 && self.boxes_left > 0,
                "Invalid MP4 box layout"
            );
            self.boxes_left -= 1;
            self.file.seek(SeekFrom::Start(pos))?;
            let mut header = [0; 8];
            self.file.read_exact(&mut header)?;
            let (size, prefix) = match u32::from_be_bytes(header[..4].try_into()?) {
                0 => (remaining, 8),
                1 => {
                    ensure!(remaining >= 16, "Truncated MP4 box");
                    let mut wide = [0; 8];
                    self.file.read_exact(&mut wide)?;
                    (u64::from_be_bytes(wide), 16)
                }
                n => (u64::from(n), 8),
            };
            ensure!((prefix..=remaining).contains(&size), "Invalid MP4 box size");
            if &header[4..] == kind {
                found.push(pos + prefix..pos + size);
            }
            pos += size;
        }
        Ok(found)
    }

    fn required(&mut self, parent: Range<u64>, kind: &[u8; 4]) -> Result<Range<u64>> {
        let mut boxes = self.children(parent, kind)?;
        ensure!(boxes.len() == 1, "Missing or ambiguous MP4 box");
        Ok(boxes.remove(0))
    }

    fn video_samples(&mut self) -> Result<Range<u64>> {
        let movie = self.required(0..self.file.metadata()?.len(), b"moov")?;
        let mut video = None;
        for track in self.children(movie, b"trak")? {
            let media = self.required(track, b"mdia")?;
            let handler = self.required(media.clone(), b"hdlr")?;
            ensure!(handler.end - handler.start >= 12, "Invalid MP4 handler");
            self.file.seek(SeekFrom::Start(handler.start + 8))?;
            let mut kind = [0; 4];
            self.file.read_exact(&mut kind)?;
            if &kind == b"vide" {
                ensure!(video.is_none(), "Ambiguous MP4 video track");
                let info = self.required(media, b"minf")?;
                video = Some(self.required(info, b"stbl")?);
            }
        }
        video.context("Missing MP4 video track")
    }
}

pub(super) fn sync_samples(path: &Path, frames: u64) -> Result<Option<[u8; 32]>> {
    let mut movie = Movie {
        file: File::open(path)?,
        boxes_left: 4096,
    };
    let video = movie.video_samples()?;
    let tables = movie.children(video, b"stss")?;
    let Some(table) = tables.first() else {
        return Ok(None); // An absent table declares every sample independently seekable.
    };
    let size = table.end - table.start;
    ensure!(tables.len() == 1 && size >= 8, "Invalid MP4 sync table");
    movie.file.seek(SeekFrom::Start(table.start))?;
    let mut input = BufReader::new(movie.file.take(size));
    let mut header = [0; 8];
    input.read_exact(&mut header)?;
    let count = u64::from(u32::from_be_bytes(header[4..].try_into()?));
    ensure!(
        header[..4] == [0; 4] && (1..=frames).contains(&count) && size == 8 + 4 * count,
        "Invalid MP4 sync sample count"
    );
    let mut hash = Sha256::new();
    let mut previous = 0;
    for _ in 0..count {
        let mut bytes = [0; 4];
        input.read_exact(&mut bytes)?;
        let sample = u64::from(u32::from_be_bytes(bytes));
        ensure!(
            sample > previous && sample <= frames,
            "Invalid MP4 sync sample"
        );
        hash.update(bytes);
        previous = sample;
    }
    // A complete, strictly increasing list is equivalent to an absent table.
    Ok((count != frames).then(|| hash.finalize().into()))
}
