//! A comparison owns one local Git object reader. Only the manifest IDs
//! requested by the snapshot engine enter it, one response at a time.

use super::{Acquisition, MAX_BLOB_BYTES, SnapshotFailure, bounded_read, valid_oid};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type Reply = Result<Vec<u8>, SnapshotFailure>;

pub(super) struct Reader {
    child: Child,
    requests: Option<Sender<String>>,
    replies: Receiver<Reply>,
    overflow: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Acquisition<'_> {
    pub(super) fn blob(&mut self, id: &str) -> Reply {
        self.check()?;
        if !valid_oid(id) {
            return Err(read_error());
        }
        if self.blobs.is_none() {
            let child = self.start_git(&["cat-file", "--batch"], Stdio::piped())?;
            let limit = MAX_BLOB_BYTES.min(self.limits.max_file_bytes);
            self.blobs = Some(Reader::new(child, limit));
        }
        let reader = self.blobs.as_ref().expect("started Git reader");
        let started = Instant::now();
        let result = reader.read(id, || self.object_guard(started, &reader.overflow));
        if result.is_err() {
            // A cancelled or incomplete frame cannot be read as another file.
            drop(self.blobs.take());
        }
        result
    }
}

impl Reader {
    fn new(mut child: Child, limit: usize) -> Self {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let stderr = child.stderr.take().expect("piped stderr");
        let overflow = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&overflow);
        let (requests, ids) = mpsc::channel::<String>();
        let (completed, replies) = mpsc::channel();
        // Both pipe operations can block. Keep cancellation and process
        // ownership on the request thread, including during large reads.
        let errors = thread::spawn(move || {
            let _ = bounded_read(stderr, 64 * 1024, flag);
        });
        let objects = thread::spawn(move || {
            for id in ids {
                let result = writeln!(stdin, "{id}")
                    .map_err(|_| read_error())
                    .and_then(|_| read_frame(&mut stdout, &id, limit));
                let failed = result.is_err();
                if completed.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Self {
            child,
            requests: Some(requests),
            replies,
            overflow,
            workers: vec![objects, errors],
        }
    }

    fn read(&self, id: &str, check: impl Fn() -> Result<(), SnapshotFailure>) -> Reply {
        self.requests
            .as_ref()
            .expect("live reader")
            .send(id.to_owned())
            .map_err(|_| read_error())?;
        loop {
            check()?;
            match self.replies.recv_timeout(Duration::from_millis(10)) {
                Ok(reply) => {
                    check()?;
                    return reply;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(read_error()),
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.requests.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn read_error() -> SnapshotFailure {
    SnapshotFailure::new(
        "GIT_READ_FAILED",
        "Git did not return a complete matching file object",
        None,
    )
}

// The newline after the exact byte count is framing, not file content.
// Bound the header first and check the size before allocating any body.
fn read_frame(reader: &mut impl BufRead, id: &str, limit: usize) -> Reply {
    let mut header = String::new();
    reader
        .take(128)
        .read_line(&mut header)
        .map_err(|_| read_error())?;
    let fields = header
        .strip_suffix('\n')
        .and_then(|s| s.strip_prefix(id))
        .ok_or_else(read_error)?;
    if fields == " missing" {
        return Err(SnapshotFailure::new(
            "GIT_OBJECT_UNAVAILABLE",
            format!("Git cannot read this local revision or object: {id} is unavailable locally"),
            None,
        ));
    }
    let size = fields
        .strip_prefix(" blob ")
        .filter(|s| s.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(read_error)?;
    if size > limit {
        return Err(SnapshotFailure::new(
            "CAPTURE_LIMIT",
            "Git output exceeded its acquisition limit",
            None,
        ));
    }
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).map_err(|_| read_error())?;
    let mut separator = [0];
    reader
        .read_exact(&mut separator)
        .map_err(|_| read_error())?;
    if separator != *b"\n" {
        return Err(read_error());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framed_objects_preserve_binary_data_and_stop_at_the_declared_length() {
        // A missing final newline, an embedded NUL, and a partial pipe
        // read must never shift the next include's identity or bytes.
        for width in [40, 64] {
            let ids = ["1".repeat(width), "a".repeat(width), "0".repeat(width)];
            let bodies = [
                vec![],
                b"\0\n\xff\r\n".to_vec(),
                (0..=255).cycle().take(16_389).collect(),
            ];
            let mut frames = Vec::new();
            for (id, body) in ids.iter().zip(&bodies) {
                writeln!(frames, "{id} blob {}", body.len()).unwrap();
                frames.extend(body);
                frames.push(b'\n');
            }
            for chunk in [1, 7, 128, 8192] {
                let mut pipe = BufReader::with_capacity(chunk, frames.as_slice());
                for (id, body) in ids.iter().zip(&bodies) {
                    assert_eq!(read_frame(&mut pipe, id, body.len()).unwrap(), *body);
                }
                assert!(pipe.fill_buf().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn no_partial_mismatched_or_oversized_object_becomes_a_source() {
        let id = "a".repeat(40);
        for n in [0, 1, 17] {
            let exact = format!("{id} blob {n}\n{}\n", "x".repeat(n));
            for cut in 0..exact.len() {
                let err = read_frame(&mut &exact.as_bytes()[..cut], &id, n).unwrap_err();
                assert_eq!(err.code, "GIT_READ_FAILED", "{n} bytes, cut {cut}");
            }
            for replacement in ["tree", "commit", "blob +", "blob -"] {
                let malformed = exact.replace("blob", replacement);
                assert!(read_frame(&mut malformed.as_bytes(), &id, n).is_err());
            }
            let signed = exact.replace("blob ", "blob +");
            assert!(read_frame(&mut signed.as_bytes(), &id, n).is_err());
            let wrong = exact.replacen('a', "b", 1);
            assert!(read_frame(&mut wrong.as_bytes(), &id, n).is_err());
            let wrong_end = format!("{}!", &exact[..exact.len() - 1]);
            assert!(read_frame(&mut wrong_end.as_bytes(), &id, n).is_err());
            let too_big = format!("{id} blob {}\n", n + 1);
            assert_eq!(
                read_frame(&mut too_big.as_bytes(), &id, n)
                    .unwrap_err()
                    .code,
                "CAPTURE_LIMIT"
            );
        }
        let missing = format!("{id} missing\n");
        assert_eq!(
            read_frame(&mut missing.as_bytes(), &id, 0)
                .unwrap_err()
                .code,
            "GIT_OBJECT_UNAVAILABLE"
        );
    }
}
