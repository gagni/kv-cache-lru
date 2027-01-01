//! Packs as objects of S3: a bucket for each model, made with its first content, or the one that the address names. In a
//! bucket, a daemon has a folder of its own. The network runs on two threads of its own, and the calls wait for it.

pub mod address;
pub mod service;

use super::{Id, Parts, Tier, id, name};
use crate::log;
use address::Address;
use object_store::path::Path;
use object_store::{MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt};
use serde_json::json;
use service::Service;
use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinSet;

/// Parts on their way at once, in each direction.
const LANES: usize = 16;
/// The longest name of a bucket, and the shortest.
const LONGEST: usize = 63;
const SHORTEST: usize = 3;

/// Buckets, and where they are.
pub trait Buckets: Send + Sync {
    /// The objects of a bucket, which may not be there.
    fn objects(&self, bucket: &str) -> io::Result<Arc<dyn ObjectStore>>;

    /// Makes a bucket; also right when it is ours already. An error when it is someone else's.
    fn create(&self, bucket: &str) -> impl Future<Output = io::Result<()>>;
}

pub struct S3<B> {
    buckets: B,
    /// The bucket of every model, when there is only one.
    named: Option<String>,
    folder: Path,
    /// The buckets that were found or made since the start.
    ready: Mutex<HashSet<String>>,
    runtime: Runtime,
}

impl S3<Service> {
    /// `folder`: that of this daemon, unless the address names one.
    pub fn connect(address: &Address, folder: &str) -> io::Result<S3<Service>> {
        let folder = if address.folder.is_empty() { folder } else { &address.folder };
        S3::over(Service::new(address)?, Some(&*address.bucket).filter(|bucket| !bucket.is_empty()), folder)
    }
}

impl<B: Buckets> S3<B> {
    pub fn over(buckets: B, named: Option<&str>, folder: &str) -> io::Result<S3<B>> {
        let runtime = Builder::new_multi_thread().worker_threads(2).thread_name("s3").enable_all().build()?;
        Ok(S3 { buckets, named: named.map(Into::into), folder: Path::from(folder), ready: Mutex::default(), runtime })
    }

    fn path(&self, id: Id) -> Path {
        self.folder.clone().join(name(id))
    }

    /// The objects of a folder, `None` when there is no such bucket.
    fn look(&self, bucket: &str, folder: &Path) -> io::Result<Option<Vec<ObjectMeta>>> {
        let objects = self.buckets.objects(bucket);
        let listed = objects.and_then(|objects| Ok(self.runtime.block_on(objects.list_with_delimiter(Some(folder)))?));
        match listed {
            Ok(listed) => Ok(Some(listed.objects)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Finds or makes the bucket that the address names, or that of a model.
    fn prepare(&self, bucket: &str) -> io::Result<()> {
        // whoever made it, a bucket that was named is used as it is
        if self.named.is_some() && self.look(bucket, &self.folder.clone().join("nothing"))?.is_some() {
            return Ok(());
        }
        // otherwise it has to be ours: anyone can have taken the name of a model, and be waiting for what comes
        self.runtime.block_on(self.buckets.create(bucket))
    }

    fn send(&self, bucket: &str, id: Id, parts: &mut Parts) -> io::Result<()> {
        let (objects, path) = (self.buckets.objects(bucket)?, self.path(id));
        let first = parts()?.unwrap_or_default();
        let Some(second) = parts()? else {
            self.runtime.block_on(objects.put(&path, first.into()))?;
            return Ok(());
        };
        let mut upload = self.runtime.block_on(objects.put_multipart(&path))?;
        let all = [first, second].into_iter().map(Ok).chain(std::iter::from_fn(|| parts().transpose()));
        if let Err(error) = self.send_parts(&mut *upload, all) {
            let _ = self.runtime.block_on(upload.abort());
            return Err(error);
        }
        self.runtime.block_on(upload.complete())?;
        Ok(())
    }

    /// Several parts at once. They are asked for outside the runtime: they can come from this very level.
    fn send_parts(&self, upload: &mut dyn MultipartUpload, parts: impl Iterator<Item = io::Result<Vec<u8>>>) -> io::Result<()> {
        let mut sending = JoinSet::new();
        for part in parts {
            if sending.len() >= LANES {
                joined(self.runtime.block_on(sending.join_next()))?;
            }
            sending.spawn_on(upload.put_part(part?.into()), self.runtime.handle());
        }
        while !sending.is_empty() {
            joined(self.runtime.block_on(sending.join_next()))?;
        }
        Ok(())
    }
}

fn joined(done: Option<Result<object_store::Result<()>, tokio::task::JoinError>>) -> io::Result<()> {
    match done {
        Some(result) => Ok(result.map_err(io::Error::other)??),
        None => Ok(()),
    }
}

/// The bucket of a model, which a space names before its first `/`, with the letters that S3 takes.
fn bucket_of(space: &str) -> String {
    let model = space.split('/').next().unwrap_or_default().to_lowercase();
    let words: Vec<&str> = model.split(|letter: char| !letter.is_ascii_alphanumeric()).filter(|word| !word.is_empty()).collect();
    let mut name = words.join("-");
    if name.len() < SHORTEST {
        name = ["kv-cache-lru", &name].join("-");
    }
    name.truncate(LONGEST);
    name.trim_end_matches('-').into()
}

impl<B: Buckets> Tier for S3<B> {
    fn named(&self) -> Option<&str> {
        self.named.as_deref()
    }

    fn bucket(&self, space: &str) -> io::Result<String> {
        let bucket = self.named.clone().unwrap_or_else(|| bucket_of(space));
        let mut ready = self.ready.lock().unwrap_or_else(PoisonError::into_inner);
        if !ready.contains(&bucket) {
            self.prepare(&bucket)?;
            log::info("a bucket is ready", json!({ "bucket": bucket, "folder": self.folder.to_string() }));
            ready.insert(bucket.clone());
        }
        Ok(bucket)
    }

    fn write(&self, bucket: &str, id: Id, parts: &mut Parts) -> io::Result<()> {
        let sent = self.send(bucket, id, parts);
        if sent.as_ref().is_err_and(|error| error.kind() == ErrorKind::NotFound) {
            // someone deleted the bucket: the next content makes it again
            self.ready.lock().unwrap_or_else(PoisonError::into_inner).remove(bucket);
        }
        sent
    }

    fn read<'a>(&self, bucket: &str, id: Id, range: Range<u64>, buffer: &'a mut Vec<u8>) -> io::Result<&'a mut [u8]> {
        let expected = range.end - range.start;
        let bytes = self.runtime.block_on(self.buckets.objects(bucket)?.get_range(&self.path(id), range))?;
        if bytes.len() as u64 != expected {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "a shorter object than expected"));
        }
        buffer.clear();
        buffer.extend_from_slice(&bytes);
        Ok(buffer)
    }

    fn lanes(&self) -> usize {
        LANES
    }

    fn delete(&self, bucket: &str, id: Id) {
        let Ok(objects) = self.buckets.objects(bucket) else { return };
        let path = self.path(id);
        self.runtime.spawn(async move {
            if let Err(error) = objects.delete(&path).await {
                log::warn("an object could not be deleted", json!({ "object": path.to_string(), "error": error.to_string() }));
            }
        });
    }

    fn list(&self, bucket: &str) -> io::Result<Vec<Id>> {
        let objects = self.look(bucket, &self.folder)?.unwrap_or_default();
        Ok(objects.iter().filter_map(|object| id(object.location.filename()?)).collect())
    }

    fn spare(&self) -> u64 {
        u64::MAX
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tiers::tests::{read, write};
    use object_store::memory::InMemory;
    use std::collections::HashMap;
    use std::time::Duration;

    /// Buckets in memory. Those of someone else are only known by name.
    #[derive(Default)]
    struct Memory {
        ours: Mutex<HashMap<String, Arc<InMemory>>>,
        taken: Vec<&'static str>,
    }

    impl Buckets for Arc<Memory> {
        fn objects(&self, bucket: &str) -> io::Result<Arc<dyn ObjectStore>> {
            let ours = self.ours.lock().unwrap().get(bucket).cloned();
            ours.map(|objects| objects as Arc<dyn ObjectStore>).ok_or_else(|| ErrorKind::NotFound.into())
        }

        async fn create(&self, bucket: &str) -> io::Result<()> {
            if self.taken.contains(&bucket) {
                return Err(io::Error::other(format!("the bucket {bucket} belongs to someone else")));
            }
            self.ours.lock().unwrap().entry(bucket.into()).or_default();
            Ok(())
        }
    }

    fn one() -> (Arc<Memory>, S3<Arc<Memory>>) {
        let memory = Arc::new(Memory::default());
        let s3 = S3::over(memory.clone(), Some("models"), "ours").unwrap();
        s3.bucket("").unwrap();
        (memory, s3)
    }

    #[test]
    fn an_object_is_read_listed_and_deleted_by_its_id() {
        let (memory, ours) = one();
        let theirs = S3::over(memory, Some("models"), "theirs").unwrap();
        write(&ours, "models", 1, &[&[0; 10], &[1; 10], &[2; 10]], false).unwrap();
        write(&ours, "models", 2, &[b"small"], false).unwrap();
        assert_eq!(read(&ours, "models", 1, 8..12).unwrap(), [0, 0, 1, 1]);
        assert!(read(&ours, "models", 1, 25..35).is_err());
        let mut ids = ours.list("models").unwrap();
        ids.sort();
        assert_eq!(ids, [1, 2]);
        assert!(theirs.list("models").unwrap().is_empty());
        ours.delete("models", 1);
        while ours.list("models").unwrap() != [2] {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(read(&ours, "models", 1, 0..1).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn a_write_that_fails_leaves_nothing() {
        let (_, ours) = one();
        assert!(write(&ours, "models", 1, &[&[0; 10], &[1; 10]], true).is_err());
        assert!(ours.list("models").unwrap().is_empty());
    }

    #[test]
    fn each_model_has_its_bucket_unless_one_is_named() {
        let memory = Arc::new(Memory { taken: vec!["taken"], ..Memory::default() });
        let each = S3::over(memory.clone(), None, "ours").unwrap();
        assert_eq!(each.named(), None);
        assert_eq!(each.bucket("one/build").unwrap(), "one");
        assert_eq!(each.bucket("Other/build").unwrap(), "other");
        write(&each, "one", 1, &[b"content"], false).unwrap();
        assert_eq!((each.list("one").unwrap().len(), each.list("other").unwrap().len()), (1, 0));
        assert!(each.bucket("taken/build").unwrap_err().to_string().contains("someone else"));

        let named = S3::over(memory.clone(), Some("one"), "theirs").unwrap();
        assert_eq!(named.named(), Some("one"));
        assert_eq!(named.bucket("other/build").unwrap(), "one");
        let missing = S3::over(memory, Some("new"), "theirs").unwrap();
        assert_eq!(missing.bucket("other/build").unwrap(), "new");
        assert!(missing.list("new").unwrap().is_empty());
    }

    #[test]
    fn a_bucket_that_someone_deletes_is_empty_then_made_again() {
        let (memory, ours) = one();
        write(&ours, "models", 1, &[b"content"], false).unwrap();
        memory.ours.lock().unwrap().clear();
        assert!(ours.list("models").unwrap().is_empty());
        assert!(write(&ours, "models", 2, &[b"content"], false).is_err());
        ours.bucket("").unwrap();
        write(&ours, "models", 3, &[b"content"], false).unwrap();
        assert_eq!(ours.list("models").unwrap(), [3]);
    }

    #[test]
    fn a_bucket_has_the_name_of_the_model() {
        for (space, bucket) in [
            ("deepseek-v4.1-flash/build 7/settings", "deepseek-v4-1-flash"),
            ("Qwen3.6_35B--A3B", "qwen3-6-35b-a3b"),
            ("-odd-/x", "odd"),
            ("v4/build", "kv-cache-lru-v4"),
            ("", "kv-cache-lru"),
            ("模型/build", "kv-cache-lru"),
        ] {
            assert_eq!(bucket_of(space), bucket, "{space}");
        }
        let long = bucket_of(&"a234567-".repeat(20));
        assert_eq!((long.len(), &long[56..]), (63, "a234567"));
    }
}
