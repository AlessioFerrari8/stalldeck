//! Incremental reader for append-only JSONL files.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Opens `path` if it is a regular file, through a link too. A FIFO would hold the reader until
/// someone wrote to it and a device may never end, and whoever can write beside the transcripts,
/// an agent too, can put one there.
fn open_regular(path: &Path) -> io::Result<File> {
    // Asked before opening, which on a FIFO would already wait.
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    File::open(path)
}

/// The text of the regular file at `path`.
pub fn read_regular(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    open_regular(path)?.read_to_string(&mut text)?;
    Ok(text)
}

pub struct TailRead {
    /// Complete new lines (without the trailing newline).
    pub lines: Vec<String>,
    /// True when the file shrank or was replaced: the caller must drop what it
    /// derived from earlier lines, because `lines` starts from the beginning again.
    pub reset: bool,
}

pub struct JsonlTail {
    path: PathBuf,
    offset: u64,
    inode: Option<u64>,
    partial: Vec<u8>,
}

impl JsonlTail {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            inode: None,
            partial: Vec::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_new(&mut self) -> io::Result<TailRead> {
        let mut file = open_regular(&self.path)?;
        let meta = file.metadata()?;
        let mut reset = false;
        if meta.len() < self.offset || self.inode.is_some_and(|i| i != meta.ino()) {
            self.offset = 0;
            self.partial.clear();
            reset = true;
        }
        self.inode = Some(meta.ino());
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);

        let mut lines = Vec::new();
        let mut start = 0;
        for (i, b) in self.partial.iter().enumerate() {
            if *b == b'\n' {
                let line = String::from_utf8_lossy(&self.partial[start..i])
                    .trim_end_matches('\r')
                    .to_string();
                if !line.is_empty() {
                    lines.push(line);
                }
                start = i + 1;
            }
        }
        self.partial.drain(..start);
        Ok(TailRead { lines, reset })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_only_new_complete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(&p, "a\nb\npart").unwrap();
        let mut t = JsonlTail::new(&p);
        let r = t.read_new().unwrap();
        assert_eq!(r.lines, ["a", "b"]);
        assert!(!r.reset);

        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        write!(f, "ial\nc\n").unwrap();
        assert_eq!(t.read_new().unwrap().lines, ["partial", "c"]);
        assert!(t.read_new().unwrap().lines.is_empty());
    }

    #[test]
    fn truncation_restarts_from_zero() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(&p, "one\ntwo\n").unwrap();
        let mut t = JsonlTail::new(&p);
        t.read_new().unwrap();
        std::fs::write(&p, "x\n").unwrap();
        let r = t.read_new().unwrap();
        assert!(r.reset);
        assert_eq!(r.lines, ["x"]);
    }

    #[test]
    fn replaced_file_restarts_from_zero() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(&p, "one\n").unwrap();
        let mut t = JsonlTail::new(&p);
        t.read_new().unwrap();
        let tmp = dir.path().join("new");
        std::fs::write(&tmp, "one\ntwo\nthree\n").unwrap();
        std::fs::rename(&tmp, &p).unwrap();
        let r = t.read_new().unwrap();
        assert!(r.reset);
        assert_eq!(r.lines, ["one", "two", "three"]);
    }

    #[test]
    fn what_is_no_regular_file_is_not_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("t.jsonl");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (done, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let tail = JsonlTail::new(&fifo).read_new().is_err();
            done.send((tail, read_regular(&fifo).is_err()))
        });
        assert_eq!(told.recv_timeout(std::time::Duration::from_secs(5)), Ok((true, true)));
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(JsonlTail::new("/nonexistent/stalltop.jsonl").read_new().is_err());
    }
}
