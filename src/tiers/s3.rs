//! Contents as objects of one folder of an S3 bucket. The access comes from `AWS_ACCESS_KEY_ID` and
//! `AWS_SECRET_ACCESS_KEY`; the network runs on two threads of its own, and the calls wait for it.

use super::{Id, PartSource, Tier, id, name};
use crate::{config, log};
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use object_store::{ClientOptions, ObjectStore, ObjectStoreExt, RetryConfig};
use serde_json::json;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinSet;

/// Parts on their way at once, in each direction.
const LANES: u64 = 16;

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

    async fn send(&self, path: &Path, parts: u64, part: &PartSource<'_>) -> io::Result<()> {
        if parts == 1 {
            self.store.put(path, part(0)?.into()).await?;
            return Ok(());
        }
        let mut upload = self.store.put_multipart(path).await?;
        let mut sending = JoinSet::new();
        let sent = async {
            for index in 0..parts {
                if sending.len() as u64 >= LANES {
                    joined(sending.join_next().await)?;
                }
                sending.spawn(upload.put_part(part(index)?.into()));
            }
            while !sending.is_empty() {
                joined(sending.join_next().await)?;
            }
            Ok(())
        };
        let sent: io::Result<()> = sent.await;
        if sent.is_err() {
            let _ = upload.abort().await;
            return sent;
        }
        upload.complete().await?;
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
    fn write(&self, id: Id, parts: u64, part: &PartSource) -> io::Result<()> {
        self.runtime.block_on(self.send(&self.path(id), parts, part))
    }

    fn read(&self, id: Id, range: Range<u64>) -> io::Result<Vec<u8>> {
        let expected = range.end - range.start;
        let bytes = self.runtime.block_on(self.store.get_range(&self.path(id), range))?;
        if bytes.len() as u64 != expected {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "a shorter object than expected"));
        }
        Ok(bytes.into())
    }

    fn lanes(&self) -> u64 {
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
    use object_store::memory::InMemory;

    #[test]
    fn an_object_is_read_listed_and_deleted_by_its_id() {
        let store = Arc::new(InMemory::new());
        let (ours, theirs) = (S3::over(store.clone(), "ours").unwrap(), S3::over(store, "theirs").unwrap());
        ours.write(1, 3, &|part| Ok(vec![part as u8; 10])).unwrap();
        ours.write(2, 1, &|_| Ok(b"small".to_vec())).unwrap();
        assert_eq!(ours.read(1, 8..12).unwrap(), [0, 0, 1, 1]);
        assert!(ours.read(1, 25..35).is_err());
        let mut ids = ours.list().unwrap();
        ids.sort();
        assert_eq!(ids, [1, 2]);
        assert!(theirs.list().unwrap().is_empty());
        ours.delete(1);
        while ours.list().unwrap() != [2] {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(ours.read(1, 0..1).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn a_write_that_fails_leaves_nothing() {
        let ours = S3::over(Arc::new(InMemory::new()), "ours").unwrap();
        let failing = |part| if part == 0 { Ok(vec![0; 10]) } else { Err(io::Error::other("lost")) };
        assert!(ours.write(1, 2, &failing).is_err());
        assert!(ours.list().unwrap().is_empty());
    }
}
