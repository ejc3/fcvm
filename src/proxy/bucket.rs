//! The documents as objects of an S3 bucket, for proxies that share no file system.
//!
//! An object is replaced whole, and only if it is still the one that was read: S3 compares the
//! ETag with `If-Match`, or makes the object only where there is none with `If-None-Match: *`.

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use reqwest::{Method, StatusCode};

use crate::fleet::coord::aws;
use crate::fleet::coord::sigv4::uri_encode;

/// A request that takes longer has failed. Hosts ask again.
const LIMIT: Duration = Duration::from_secs(5);
/// How often a write is tried that S3 would not compare, because another was under way.
const TRIES: u32 = 5;

pub struct Bucket {
    base: String,
    /// `/bucket/`
    root: String,
    /// What every key begins with: empty, or with a `/` at its end.
    prefix: String,
    region: String,
    chain: aws::CredentialChain,
    http: reqwest::Client,
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "s3:/{}{}", self.root, self.prefix)
    }
}

impl Bucket {
    /// `place` is BUCKET or BUCKET/PREFIX. The region is AWS_REGION, or the one this machine is in.
    /// AWS_ENDPOINT_URL_S3 names another service that speaks S3.
    pub fn open(place: &str) -> Result<Self> {
        let runtime = tokio::runtime::Handle::current();
        let region = match std::env::var("AWS_REGION") {
            Ok(region) => region,
            Err(_) => runtime
                .block_on(aws::imds("placement/region"))
                .context("s3:// needs AWS_REGION on a machine outside EC2")?,
        };
        let base = std::env::var("AWS_ENDPOINT_URL_S3")
            .unwrap_or_else(|_| format!("https://s3.{region}.amazonaws.com"));
        Self::at(&base, &region, place, aws::CredentialChain::unfenced()?)
    }

    fn at(base: &str, region: &str, place: &str, chain: aws::CredentialChain) -> Result<Self> {
        let (bucket, prefix) = place.split_once('/').unwrap_or((place, ""));
        let prefix = prefix.trim_matches('/');
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_./".contains(&byte);
        ensure!(
            !bucket.is_empty() && place.bytes().all(plain),
            "s3://{place}: a bucket and a prefix of letters, digits, - _ . and / are needed"
        );
        // An HTTP client takes them out of a path, after it was signed.
        ensure!(
            !place.split('/').any(|part| part == "." || part == ".."),
            "s3://{place}: a prefix cannot have . or .. in it"
        );
        Ok(Self {
            base: base.to_string(),
            root: format!("/{bucket}/"),
            prefix: match prefix {
                "" => String::new(),
                prefix => format!("{prefix}/"),
            },
            region: region.to_string(),
            chain,
            http: crate::tls_provider::client_builder()
                .timeout(LIMIT)
                .build()?,
            runtime: tokio::runtime::Handle::current(),
        })
    }

    /// One request, for which this thread waits: it must not be one of the runtime's own.
    fn ask(
        &self,
        method: Method,
        path: &str,
        query: &str,
        condition: Option<(&str, String)>,
        body: &[u8],
    ) -> Result<(StatusCode, Option<String>, Vec<u8>)> {
        let extra: Vec<_> = condition.into_iter().collect();
        let (status, headers, body) = self.runtime.block_on(aws::signed_with_headers(
            &self.chain,
            &self.http,
            &self.base,
            method,
            path,
            query,
            &self.region,
            "s3",
            &extra,
            body.to_vec(),
        ))?;
        let etag = headers.get(reqwest::header::ETAG);
        let etag = etag.and_then(|etag| etag.to_str().ok()).map(str::to_string);
        Ok((status, etag, body))
    }

    fn path(&self, name: &str) -> String {
        format!("{}{}{name}", self.root, self.prefix)
    }

    /// What is there, and its ETag.
    pub fn read(&self, name: &str) -> Result<Option<(Vec<u8>, String)>> {
        let (status, etag, body) = self.ask(Method::GET, &self.path(name), "", None, &[])?;
        match status {
            StatusCode::OK => Ok(Some((body, etag.context("S3 gave no ETag")?))),
            StatusCode::NOT_FOUND if code(&body) == "NoSuchKey" => Ok(None),
            _ => Err(failed("reading", name, status, &body)),
        }
    }

    /// Put `body` over the object with the ETag `over`, or where there is none. False if something
    /// else is there.
    pub fn write(&self, name: &str, over: Option<&str>, body: &[u8]) -> Result<bool> {
        self.change(Method::PUT, name, over, body)
    }

    pub fn remove(&self, name: &str, over: &str) -> Result<bool> {
        self.change(Method::DELETE, name, Some(over), &[])
    }

    fn change(&self, method: Method, name: &str, over: Option<&str>, body: &[u8]) -> Result<bool> {
        let condition = match over {
            Some(etag) => ("if-match", etag.to_string()),
            None => ("if-none-match", "*".to_string()),
        };
        let path = self.path(name);
        for attempt in 1.. {
            let (status, _, answer) =
                self.ask(method.clone(), &path, "", Some(condition.clone()), body)?;
            match status {
                StatusCode::OK | StatusCode::NO_CONTENT => return Ok(true),
                StatusCode::PRECONDITION_FAILED => return Ok(false),
                StatusCode::NOT_FOUND if over.is_some() && code(&answer) == "NoSuchKey" => {
                    return Ok(false)
                }
                StatusCode::CONFLICT if attempt < TRIES => {
                    std::thread::sleep(Duration::from_millis(50 * u64::from(attempt)));
                }
                _ => return Err(failed("changing", name, status, &answer)),
            }
        }
        unreachable!("the last attempt returns")
    }

    /// The name and the ETag of every object.
    pub fn list(&self) -> Result<Vec<(String, String)>> {
        let (mut found, mut more) = (Vec::new(), None);
        loop {
            let token =
                more.map(|token: String| format!("continuation-token={}&", uri_encode(&token)));
            let query = format!(
                "{}list-type=2&prefix={}",
                token.unwrap_or_default(),
                uri_encode(&self.prefix)
            );
            let (status, _, body) = self.ask(Method::GET, &self.root, &query, None, &[])?;
            if status != StatusCode::OK {
                return Err(failed("listing", &self.prefix, status, &body));
            }
            let body = String::from_utf8(body).context("S3's list")?;
            // S3 says 200 before it has the list, which can then end anywhere.
            let truncated = aws::xml_tag(&body, "IsTruncated");
            let whole = body.trim_end().ends_with("</ListBucketResult>")
                && body.matches("<Contents>").count() == body.matches("</Contents>").count();
            let more_follow = match truncated.as_deref() {
                Some("true") if whole => true,
                Some("false") if whole => false,
                _ => anyhow::bail!("S3's list of {:?} is not whole", self.prefix),
            };
            for object in body.split("<Contents>").skip(1) {
                let key = aws::xml_tag(object, "Key").context("an object without a key")?;
                let etag = aws::xml_tag(object, "ETag").context("an object without an ETag")?;
                if let Some(name) = key.strip_prefix(&self.prefix) {
                    found.push((name.to_string(), etag.replace("&quot;", "\"")));
                }
            }
            if !more_follow {
                return Ok(found);
            }
            let token = aws::xml_tag(&body, "NextContinuationToken");
            more = Some(token.context("S3's list ends early")?);
        }
    }
}

fn code(body: &[u8]) -> String {
    aws::xml_tag(&String::from_utf8_lossy(body), "Code").unwrap_or_default()
}

fn failed(doing: &str, name: &str, status: StatusCode, body: &[u8]) -> anyhow::Error {
    anyhow::anyhow!("{doing} {name:?} in the bucket: {status} {}", code(body))
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Request, State};
    use axum::http::HeaderMap;
    use axum::response::{IntoResponse, Response};

    use super::*;

    /// As much of S3 as [`Bucket`] uses, with ten objects to a page of a list.
    pub struct FakeS3 {
        runtime: tokio::runtime::Runtime,
        base: String,
        state: Shared,
    }

    type Shared = Arc<Mutex<Objects>>;

    #[derive(Default)]
    struct Objects {
        /// By key, with the number of the write that made them.
        all: BTreeMap<String, (Vec<u8>, u64)>,
        /// What a list says, and what it says instead.
        garble: Option<(&'static str, &'static str)>,
        writes: u64,
        reads: usize,
        ignore_conditions: bool,
        /// The status of the answer to the next write, and whether it happens nevertheless.
        fail_next: Option<(u16, bool)>,
    }

    fn says(status: u16, code: &str) -> Response {
        let status = StatusCode::from_u16(status).unwrap();
        (status, format!("<Error><Code>{code}</Code></Error>")).into_response()
    }

    async fn answer(State(state): State<Shared>, request: Request) -> Response {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let mut state = state.lock().unwrap();
        assert!(parts.headers.contains_key("authorization"));
        let Some(key) = parts.uri.path().strip_prefix("/bucket/") else {
            return says(404, "NoSuchBucket");
        };
        match parts.method {
            Method::GET if key.is_empty() => state.list(parts.uri.query().unwrap()),
            Method::GET => {
                state.reads += 1;
                match state.all.get(key) {
                    Some((bytes, write)) => {
                        ([("etag", format!("\"{write}\""))], bytes.clone()).into_response()
                    }
                    None => says(404, "NoSuchKey"),
                }
            }
            method => state.change(method == Method::PUT, key, &parts.headers, &body),
        }
    }

    impl Objects {
        fn list(&self, query: &str) -> Response {
            let value = |name: &str| {
                let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
                let (_, value) = pairs.find(|(key, _)| *key == name)?;
                let value = percent_encoding::percent_decode_str(value);
                Some(value.decode_utf8().unwrap().into_owned())
            };
            let (prefix, after) = (value("prefix").unwrap(), value("continuation-token"));
            let after = after.unwrap_or_default();
            let all = self.all.iter().filter(|(key, _)| key.starts_with(&prefix));
            let rest: Vec<_> = all.filter(|(key, _)| **key > after).collect();
            let mut xml = format!(
                "<ListBucketResult><IsTruncated>{}</IsTruncated>",
                rest.len() > 10
            );
            for (key, (_, write)) in rest.iter().take(10) {
                xml += &format!(
                    "<Contents><Key>{key}</Key><ETag>&quot;{write}&quot;</ETag></Contents>"
                );
            }
            if let Some((last, _)) = rest.get(9) {
                xml += &format!("<NextContinuationToken>{last}</NextContinuationToken>");
            }
            xml += "</ListBucketResult>";
            if let Some((found, instead)) = &self.garble {
                xml = xml.replace(found, instead);
            }
            xml.into_response()
        }

        fn change(&mut self, put: bool, key: &str, headers: &HeaderMap, body: &[u8]) -> Response {
            let fail = self.fail_next.take();
            if let Some((status, false)) = fail {
                return says(status, "ConditionalRequestConflict");
            }
            let header = |name: &str| headers.get(name).map(|value| value.to_str().unwrap());
            let there = self.all.get(key).map(|(_, write)| format!("\"{write}\""));
            let holds = match (header("if-match"), header("if-none-match")) {
                (Some(_), None) if there.is_none() => return says(404, "NoSuchKey"),
                (Some(etag), None) => there.as_deref() == Some(etag),
                (None, Some("*")) => there.is_none(),
                other => panic!("conditions {other:?}"),
            };
            if !holds && !self.ignore_conditions {
                return says(412, "PreconditionFailed");
            }
            self.writes += 1;
            match put {
                true => self
                    .all
                    .insert(key.to_string(), (body.to_vec(), self.writes)),
                false => self.all.remove(key),
            };
            match fail {
                Some((status, _)) => says(status, "InternalError"),
                None => StatusCode::OK.into_response(),
            }
        }
    }

    impl FakeS3 {
        pub fn start() -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0");
            let listener = runtime.block_on(listener).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let state = Shared::default();
            let app = axum::Router::new()
                .fallback(answer)
                .with_state(state.clone());
            runtime.spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                runtime,
                base,
                state,
            }
        }

        pub fn bucket(&self) -> Bucket {
            let _runtime = self.runtime.enter();
            let chain = aws::CredentialChain::of_test().unwrap();
            Bucket::at(&self.base, "eu-west-9", "bucket/a/prefix/", chain).unwrap()
        }

        pub fn fail_next(&self, status: u16, happens: bool) {
            self.state.lock().unwrap().fail_next = Some((status, happens));
        }

        pub fn ignore_conditions(&self) {
            self.state.lock().unwrap().ignore_conditions = true;
        }

        pub fn reads(&self) -> usize {
            self.state.lock().unwrap().reads
        }
    }

    /// The proxy takes the VMs that a list leaves out for gone, and S3 can answer 200 with a list
    /// that is not whole.
    #[test]
    fn a_list_that_is_not_whole_is_an_error() {
        let s3 = FakeS3::start();
        let _runtime = s3.runtime.enter();
        let bucket = s3.bucket();
        assert!(bucket.write("one", None, b"1").unwrap());
        for garble in [
            ("</ListBucketResult>", ""),
            ("<IsTruncated>false</IsTruncated>", ""),
            ("<IsTruncated>false", "<IsTruncated>"),
            ("</Contents>", ""),
            ("<Contents>", "<Contents >"),
        ] {
            s3.state.lock().unwrap().garble = Some(garble);
            assert!(bucket.list().is_err(), "{garble:?}");
        }
        s3.state.lock().unwrap().garble = None;
        assert_eq!(bucket.list().unwrap().len(), 1);
    }

    /// A document that is not there means that no host has the VM. A bucket that is not there, or
    /// that was named wrong, means nothing.
    #[test]
    fn a_bucket_that_is_not_there_is_an_error() {
        let s3 = FakeS3::start();
        let _runtime = s3.runtime.enter();
        let chain = aws::CredentialChain::of_test().unwrap();
        let gone = Bucket::at(&s3.base, "eu-west-9", "gone", chain).unwrap();
        for answer in [
            gone.read("x").map(drop),
            gone.write("x", None, b"").map(drop),
            gone.remove("x", "\"1\"").map(drop),
            gone.list().map(drop),
        ] {
            let error = answer.unwrap_err().to_string();
            assert!(error.contains("NoSuchBucket"), "{error}");
        }
    }

    #[test]
    fn a_place_is_a_bucket_and_a_prefix() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let at = |place: &str| {
            let chain = aws::CredentialChain::of_test().unwrap();
            Bucket::at("http://127.0.0.1:1", "eu-west-9", place, chain)
        };
        assert_eq!(at("b").unwrap().path("x"), "/b/x");
        assert_eq!(at("b/").unwrap().path("x"), "/b/x");
        assert_eq!(at("b/c/d/").unwrap().path("x"), "/b/c/d/x");
        for wrong in ["", "/c", "b/c d", "b/?c", "b/a/../c", "b/./c"] {
            at(wrong).unwrap_err();
        }
    }
}
