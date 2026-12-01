//! The coder's field-notes store: one JSON notebook, `<data_dir>/field-notes.json`,
//! written 0600 via temp file + rename under the same cross-process lock the
//! secrets vault uses (`locked_file`). A missing file is an empty notebook; a
//! corrupt one is an error and is never overwritten.

#![allow(dead_code)] // wired into the agent builder by the next task; remove then.

use std::path::{Path, PathBuf};

use aivyx_fieldnotes::{
    Notebook, NotesStore, Op, OpResult, Refusal, StoreError, decode, encode,
};
use aivyx_secrets::Scrubber;
use async_trait::async_trait;

use crate::locked_file::{FileLock, read_bytes, write_private};

const NOTES_FILE: &str = "field-notes.json";
const LOCK_FILE: &str = ".field-notes.lock";

#[derive(Debug, Clone)]
pub struct CoderNotesStore {
    path: PathBuf,
}

fn backend(msg: String) -> StoreError {
    StoreError::Backend(msg)
}

fn load_at(path: &Path) -> Result<Notebook, StoreError> {
    match read_bytes(path).map_err(backend)? {
        None => Ok(Notebook::default()),
        Some(bytes) => decode(&bytes),
    }
}

impl CoderNotesStore {
    pub fn open(data_dir: &Path) -> Self {
        CoderNotesStore { path: data_dir.join(NOTES_FILE) }
    }

    fn lock_path(&self) -> PathBuf {
        self.path.with_file_name(LOCK_FILE)
    }
}

#[async_trait]
impl NotesStore for CoderNotesStore {
    async fn load(&self) -> Result<Notebook, StoreError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = FileLock::acquire(&this.lock_path()).map_err(backend)?;
            load_at(&this.path)
        })
        .await
        .map_err(|e| backend(format!("field notes task failed: {e}")))?
    }

    async fn apply(
        &self,
        op: Op,
        scrubber: &Scrubber,
        now: u64,
    ) -> Result<Result<OpResult, Refusal>, StoreError> {
        // Direct, not `spawn_blocking`: `Scrubber` is neither `Clone` nor
        // `'static`. The critical section is one small file and never awaits
        // while holding the lock, so blocking here cannot deadlock.
        let _lock = FileLock::acquire(&self.lock_path()).map_err(backend)?;
        let mut next = load_at(&self.path)?;
        match next.apply(op, scrubber, now) {
            Ok(done) => {
                write_private(&self.path, &encode(&next)).map_err(backend)?;
                Ok(Ok(done))
            }
            Err(refusal) => Ok(Err(refusal)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivyx_fieldnotes::ProposalRequest;

    fn propose(key: &str) -> Op {
        Op::Propose {
            request: ProposalRequest {
                target: "web".into(),
                kind: None,
                key: key.into(),
                value: "v".into(),
                reason: "r".into(),
                evidence: None,
                session: "s".into(),
            },
            citation: None,
        }
    }

    fn scrub() -> Scrubber {
        Scrubber::new(&[])
    }

    #[tokio::test]
    async fn round_trip_missing_is_empty_then_persists() {
        let d = tempfile::tempdir().unwrap();
        let s = CoderNotesStore::open(d.path());
        assert_eq!(s.load().await.unwrap(), Notebook::default());
        s.apply(propose("k"), &scrub(), 1).await.unwrap().unwrap();
        let again = CoderNotesStore::open(d.path()).load().await.unwrap();
        assert_eq!(again.queue.len(), 1);
        assert_eq!(again.queue[0].id, 1);
    }

    #[tokio::test]
    async fn the_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let s = CoderNotesStore::open(d.path());
        s.apply(propose("k"), &scrub(), 1).await.unwrap().unwrap();
        let mode = std::fs::metadata(d.path().join(NOTES_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn a_corrupt_file_is_an_error_and_left_untouched() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(NOTES_FILE);
        std::fs::write(&p, b"{ not json").unwrap();
        let s = CoderNotesStore::open(d.path());
        assert!(matches!(s.load().await, Err(StoreError::Corrupt(_))));
        assert!(matches!(
            s.apply(propose("k"), &scrub(), 1).await,
            Err(StoreError::Corrupt(_))
        ));
        assert_eq!(std::fs::read(&p).unwrap(), b"{ not json");
    }

    #[tokio::test]
    async fn a_refusal_leaves_the_file_untouched() {
        let d = tempfile::tempdir().unwrap();
        let s = CoderNotesStore::open(d.path());
        s.apply(propose("k"), &scrub(), 1).await.unwrap().unwrap();
        let before = std::fs::read(d.path().join(NOTES_FILE)).unwrap();
        let r = s.apply(Op::Reject { id: 99 }, &scrub(), 2).await.unwrap();
        assert!(r.is_err());
        assert_eq!(std::fs::read(d.path().join(NOTES_FILE)).unwrap(), before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_stores_on_one_path_lose_no_proposal() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (CoderNotesStore::open(d.path()), CoderNotesStore::open(d.path()));
        let (ta, tb) = (
            tokio::spawn(async move { a.apply(propose("a"), &Scrubber::new(&[]), 1).await }),
            tokio::spawn(async move { b.apply(propose("b"), &Scrubber::new(&[]), 1).await }),
        );
        ta.await.unwrap().unwrap().unwrap();
        tb.await.unwrap().unwrap().unwrap();
        let nb = CoderNotesStore::open(d.path()).load().await.unwrap();
        let mut ids: Vec<u64> = nb.queue.iter().map(|p| p.id).collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2]);
    }
}
