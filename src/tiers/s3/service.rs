//! An S3 service: the objects of its buckets, through the library, and the buckets, which that library does not make.

use super::Buckets;
use super::address::Address;
use object_store::aws::{AmazonS3Builder, AwsAuthorizer, AwsCredential};
use object_store::client::{HttpClient, HttpConnector, HttpError, HttpRequest, ReqwestConnector};
use object_store::{ClientOptions, HeaderValue, ObjectStore, RetryConfig};
use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const HOW: &str = "in s3.url or KV_CACHE_LRU_S3_BUCKET";

pub struct Service {
    address: Address,
    options: ClientOptions,
    http: HttpClient,
    /// By bucket. Each one keeps its connections open.
    objects: Mutex<HashMap<String, Arc<dyn ObjectStore>>>,
}

impl Service {
    pub fn new(address: &Address) -> io::Result<Service> {
        let clear = address.service().starts_with("http://");
        let options = ClientOptions::new().with_timeout(Duration::from_secs(30)).with_allow_http(clear);
        let http = ReqwestConnector::default().connect(&options)?;
        Ok(Service { address: address.clone(), options, http, objects: Mutex::default() })
    }

    /// One request about a bucket, or about all of them (`""`). Returns the status of the answer and its text.
    pub async fn ask(&self, method: &str, bucket: &str, body: String) -> io::Result<(u16, String)> {
        let service = self.address.service();
        let mut request = HttpRequest::new(body.into());
        *request.method_mut() = method.parse().map_err(io::Error::other)?;
        *request.uri_mut() = format!("{service}/{bucket}").parse().map_err(io::Error::other)?;
        if method == "PUT" && request.body().is_empty() {
            // AWS wants a length, and the client gives none for an empty body
            request.headers_mut().insert("content-length", HeaderValue::from_static("0"));
        }
        if let Some(keys) = &self.address.keys {
            let keys = AwsCredential { key_id: keys.id.clone(), secret_key: keys.secret.clone(), token: keys.token.clone() };
            AwsAuthorizer::new(&keys, "s3", self.address.region()).try_authorize(&mut request, None)?;
        }
        let silent = |error: HttpError| io::Error::other(format!("{service} does not answer: {}", cause(&error)));
        let answer = self.http.execute(request).await.map_err(silent)?;
        let status = answer.status().as_u16();
        let text = answer.into_body().bytes().await.map_err(silent)?;
        Ok((status, String::from_utf8_lossy(&text).into_owned()))
    }
}

impl Buckets for Service {
    fn objects(&self, bucket: &str) -> io::Result<Arc<dyn ObjectStore>> {
        let mut known = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(objects) = known.get(bucket) {
            return Ok(objects.clone());
        }
        // what the address does not say is not looked for elsewhere
        let mut builder = AmazonS3Builder::new()
            .with_endpoint(self.address.service())
            .with_region(self.address.region())
            .with_bucket_name(bucket)
            .with_client_options(self.options.clone())
            .with_skip_signature(self.address.keys.is_none())
            // a cache that waits long is worth nothing: the tokens are read again instead
            .with_retry(RetryConfig {
                max_retries: 2,
                retry_timeout: Duration::from_secs(20),
                ..RetryConfig::default()
            });
        if let Some(keys) = &self.address.keys {
            builder = builder.with_access_key_id(&keys.id).with_secret_access_key(&keys.secret);
            if let Some(token) = &keys.token {
                builder = builder.with_token(token);
            }
        }
        let objects: Arc<dyn ObjectStore> = Arc::new(builder.build()?);
        known.insert(bucket.into(), objects.clone());
        Ok(objects)
    }

    async fn create(&self, bucket: &str) -> io::Result<()> {
        let region = self.address.region();
        let place = format!(
            "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <LocationConstraint>{region}</LocationConstraint></CreateBucketConfiguration>"
        );
        // AWS refuses the name of its first region there
        let (status, answer) = self.ask("PUT", bucket, if region == "us-east-1" { String::new() } else { place }).await?;
        match (status, code(&answer)) {
            (200..300, _) | (_, "BucketAlreadyOwnedByYou") => Ok(()),
            // some services say this of every bucket that is there: then it has to be one of ours
            (_, "BucketAlreadyExists") => {
                let (_, ours) = self.ask("GET", "", String::new()).await?;
                let theirs = || io::Error::other(format!("the bucket {bucket} belongs to someone else: name another one {HOW}"));
                ours.contains(&format!("<Name>{bucket}</Name>")).then_some(()).ok_or_else(theirs)
            }
            (_, code) => {
                Err(io::Error::other(format!("the bucket {bucket} could not be made ({status} {code}): name one that exists {HOW}")))
            }
        }
    }
}

/// The last cause of an error is the one that helps: a name that is not known, a connection that is refused.
fn cause(mut error: &dyn Error) -> String {
    while let Some(deeper) = error.source() {
        error = deeper;
    }
    error.to_string()
}

/// The code of an error in the answer of a service.
fn code(answer: &str) -> &str {
    let after = answer.split_once("<Code>").map_or("", |(_, after)| after);
    after.split_once("</Code>").map_or("", |(code, _)| code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};
    use tokio::runtime::Builder;

    /// A service that gives these answers in turn, with the requests that it gets.
    fn service(access: &str, parameters: &str, answers: &[(u16, &str)]) -> (Service, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("s3://{access}{}?ssl=false{parameters}", listener.local_addr().unwrap());
        let answer = |(status, text): &(u16, &str)| {
            format!("HTTP/1.1 {status} \r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len())
        };
        let answers: Vec<String> = answers.iter().map(answer).collect();
        let requests = thread::spawn(move || {
            let served = answers.iter().map(|answer| {
                let mut client = BufReader::new(listener.accept().unwrap().0);
                let (mut request, mut start) = (String::new(), 0);
                while request[start..] != *"\r\n" {
                    start = request.len();
                    client.read_line(&mut request).unwrap();
                }
                let length = request.split("content-length: ").nth(1).and_then(|rest| rest.split("\r\n").next());
                let mut body = vec![0; length.map_or(0, |length| length.parse().unwrap())];
                client.read_exact(&mut body).unwrap();
                client.get_mut().write_all(answer.as_bytes()).unwrap();
                request + &String::from_utf8(body).unwrap()
            });
            served.collect()
        });
        (Service::new(&address.try_into().unwrap()).unwrap(), requests)
    }

    fn create(service: &Service) -> Result<(), String> {
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(service.create("model")).map_err(|error| error.to_string())
    }

    fn error(code: &str) -> String {
        format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>Why</Message></Error>")
    }

    #[test]
    fn a_bucket_is_made_in_the_region_of_the_address() {
        let (elsewhere, requests) = service("KEY:SECRET@", "&region=eu&session_token=TOKEN", &[(200, "")]);
        create(&elsewhere).unwrap();
        let request = &requests.join().unwrap()[0];
        assert!(request.starts_with("PUT /model HTTP/1.1\r\n") && !request.contains("SECRET"), "{request}");
        for part in ["<LocationConstraint>eu</LocationConstraint>", "/eu/s3/aws4_request", "x-amz-security-token: TOKEN"] {
            assert!(request.contains(part), "{part} is not in {request}");
        }
        let (first, requests) = service("", "", &[(200, "")]);
        create(&first).unwrap();
        let request = &requests.join().unwrap()[0];
        assert!(request.ends_with("\r\n\r\n") && request.contains("content-length: 0"), "{request}");
        assert!(!request.contains("authorization"), "without a key, nothing is signed: {request}");
    }

    #[test]
    fn a_bucket_is_ours_when_the_service_says_so_or_lists_it() {
        let (ours, taken) = (error("BucketAlreadyOwnedByYou"), error("BucketAlreadyExists"));
        let list = |name: &str| format!("<Buckets><Bucket><Name>{name}</Name></Bucket></Buckets>");
        let asked = |answers: &[(u16, &str)]| {
            let (service, requests) = service("KEY:SECRET@", "", answers);
            (create(&service), requests.join().unwrap().len())
        };
        assert_eq!(asked(&[(409, &ours)]), (Ok(()), 1));
        assert_eq!(asked(&[(409, &taken), (200, &list("model"))]), (Ok(()), 2));
        for answer in [(200, &*list("model-2")), (403, &error("AccessDenied"))] {
            let (refused, _) = asked(&[(409, &taken), answer]);
            let refused = refused.unwrap_err();
            assert!(refused.contains("model belongs to someone else") && refused.contains(HOW), "{refused}");
        }
        let refused = asked(&[(403, &error("AccessDenied"))]).0.unwrap_err();
        assert!(refused.contains("403 AccessDenied") && refused.contains(HOW), "{refused}");
    }

    #[test]
    fn a_bucket_that_is_not_there_is_told_from_other_failures() {
        let list = |answer: &(u16, &str)| {
            // (the library asks again when the service is at fault)
            let (service, _) = service("KEY:SECRET@", "", &[*answer, *answer, *answer]);
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            let listed = runtime.block_on(service.objects("model").unwrap().list_with_delimiter(None));
            io::Error::from(listed.unwrap_err()).kind()
        };
        assert_eq!(list(&(404, &error("NoSuchBucket"))), io::ErrorKind::NotFound);
        assert_eq!(list(&(403, &error("AccessDenied"))), io::ErrorKind::Other);
        assert_eq!(list(&(503, &error("SlowDown"))), io::ErrorKind::Other);
    }

    #[test]
    fn a_service_that_does_not_answer_is_named_without_the_secret() {
        let (service, requests) = service("KEY:SECRET@", "", &[]);
        requests.join().unwrap();
        let silent = create(&service).unwrap_err();
        assert!(silent.starts_with("http://127.0.0.1:") && silent.contains("does not answer: ") && !silent.contains("SECRET"), "{silent}");
    }
}
