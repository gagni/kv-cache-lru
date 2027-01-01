//! Packs as objects of one folder of an S3 bucket. The access comes from `AWS_ACCESS_KEY_ID` and
//! `AWS_SECRET_ACCESS_KEY`; the network runs on two threads of its own, and the calls wait for it.

use super::{Id, Parts, Tier, id, name};
use crate::{config, log};
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use object_store::{ClientOptions, MultipartUpload, ObjectStore, ObjectStoreExt, RetryConfig};
use serde_json::json;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinSet;

/// Parts on their way at once, in each direction.
const LANES: usize = 16;

pub struct S3 {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
    runtime: Runtime,
}

impl S3 {
    pub fn connect(settings: &config::S3) -> io::Result<S3> {
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(&settings.bucket)
            .with_region(&settings.region)
            .with_client_options(ClientOptions::new().with_timeout(Duration::from_secs(30)))
            // a cache that waits long is worth nothing: the tokens are read again instead
            .with_retry(RetryConfig {
                max_retries: 2,
                retry_timeout: Duration::from_secs(20),
                ..RetryConfig::default()
            });
        if !settings.endpoint.is_empty() {
            let clear = settings.endpoint.starts_with("http://");
            builder = builder.with_endpoint(&settings.endpoint).with_allow_http(clear);
        }
        S3::over(Arc::new(builder.build()?), &settings.prefix)
    }

    /// Over any store of objects.
    pub fn over(store: Arc<dyn ObjectStore>, prefix: &str) -> io::Result<S3> {
        let runtime = Builder::new_multi_thread().worker_threads(2).thread_name("s3").enable_all().build()?;
        Ok(S3 { store, prefix: Path::from(prefix), runtime })
    }

    fn path(&self, id: Id) -> Path {
        self.prefix.clone().join(name(id))
    }

    /// Several parts at once. They are asked for outside the runtime: they can come from this very level.
    fn send(&self, upload: &mut dyn MultipartUpload, parts: impl Iterator<Item = io::Result<Vec<u8>>>) -> io::Result<()> {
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

impl Tier for S3 {
    fn write(&self, id: Id, parts: &mut Parts) -> io::Result<()> {
        let path = self.path(id);
        let first = parts()?.unwrap_or_default();
        let Some(second) = parts()? else {
            self.runtime.block_on(self.store.put(&path, first.into()))?;
            return Ok(());
        };
        let mut upload = self.runtime.block_on(self.store.put_multipart(&path))?;
        let all = [first, second].into_iter().map(Ok).chain(std::iter::from_fn(|| parts().transpose()));
        if let Err(error) = self.send(&mut *upload, all) {
            let _ = self.runtime.block_on(upload.abort());
            return Err(error);
        }
        self.runtime.block_on(upload.complete())?;
        Ok(())
    }

    fn read<'a>(&self, id: Id, range: Range<u64>, buffer: &'a mut Vec<u8>) -> io::Result<&'a mut [u8]> {
        let expected = range.end - range.start;
        let bytes = self.runtime.block_on(self.store.get_range(&self.path(id), range))?;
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

    fn delete(&self, id: Id) {
        let (store, path) = (self.store.clone(), self.path(id));
        self.runtime.spawn(async move {
            if let Err(error) = store.delete(&path).await {
                log::warn("an object could not be deleted", json!({ "object": path.to_string(), "error": error.to_string() }));
            }
        });
    }

    fn list(&self) -> io::Result<Vec<Id>> {
        let listed = self.runtime.block_on(self.store.list_with_delimiter(Some(&self.prefix)))?;
        Ok(listed.objects.iter().filter_map(|object| id(object.location.filename()?)).collect())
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

    #[test]
    fn an_object_is_read_listed_and_deleted_by_its_id() {
        let store = Arc::new(InMemory::new());
        let (ours, theirs) = (S3::over(store.clone(), "ours").unwrap(), S3::over(store, "theirs").unwrap());
        write(&ours, 1, &[&[0; 10], &[1; 10], &[2; 10]], false).unwrap();
        write(&ours, 2, &[b"small"], false).unwrap();
        assert_eq!(read(&ours, 1, 8..12).unwrap(), [0, 0, 1, 1]);
        assert!(read(&ours, 1, 25..35).is_err());
        let mut ids = ours.list().unwrap();
        ids.sort();
        assert_eq!(ids, [1, 2]);
        assert!(theirs.list().unwrap().is_empty());
        ours.delete(1);
        while ours.list().unwrap() != [2] {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(read(&ours, 1, 0..1).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn a_write_that_fails_leaves_nothing() {
        let ours = S3::over(Arc::new(InMemory::new()), "ours").unwrap();
        assert!(write(&ours, 1, &[&[0; 10], &[1; 10]], true).is_err());
        assert!(ours.list().unwrap().is_empty());
    }
}
