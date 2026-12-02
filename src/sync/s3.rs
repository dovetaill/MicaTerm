use std::collections::HashSet;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use http::{HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{
    backend::{PutCondition, RemoteObjectMeta},
    http_client::{
        DEFAULT_TIMEOUT, HttpFailure, HttpResponse, NormalizedSyncTarget, SyncHttpClient,
        child_text, xml_document,
    },
    model::{SyncError, SyncProviderKind},
};

const PUT_SUCCESS: &[StatusCode] = &[StatusCode::OK, StatusCode::CREATED, StatusCode::NO_CONTENT];

pub struct SignedS3Request {
    pub uri: Uri,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub canonical_request: String,
    pub string_to_sign: String,
}

fn hmac_sha256(key: &[u8], data: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of any size");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().into()
}

/// The returned URI is the wire URI. `None` addresses the bucket (e.g. ListObjectsV2).
#[allow(clippy::too_many_arguments)]
pub fn sign_s3_v4_request(
    target: &NormalizedSyncTarget,
    method: &Method,
    object: Option<&str>,
    query: &[(&str, &str)],
    body: &[u8],
    condition: &PutCondition,
    extra_headers: &[(HeaderName, HeaderValue)],
    credentials: (&str, &str),
    now: DateTime<Utc>,
) -> Result<SignedS3Request, SyncError> {
    let uri = target.s3_uri(object, query)?;
    let host = uri.authority().expect("normalized absolute URI").as_str();
    let date = now.format("%Y%m%d").to_string();
    let timestamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let payload_hash = hex::encode(Sha256::digest(body));
    let mut headers = vec![
        (
            header::HOST,
            HeaderValue::from_str(host).expect("URI authority is ASCII"),
        ),
        (
            HeaderName::from_static("x-amz-content-sha256"),
            HeaderValue::from_str(&payload_hash).unwrap(),
        ),
        (
            HeaderName::from_static("x-amz-date"),
            HeaderValue::from_str(&timestamp).unwrap(),
        ),
    ];
    headers.extend(condition.header()?);
    for (name, value) in extra_headers {
        if *name == header::AUTHORIZATION || headers.iter().any(|(existing, _)| existing == name) {
            return Err(SyncError::Storage(format!("S3 签名头重复：{name}")));
        }
        headers.push((name.clone(), value.clone()));
    }
    headers.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    let signed = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let mut canonical_headers = String::new();
    for (name, value) in &headers {
        let text = value
            .to_str()
            .map_err(|e| SyncError::Storage(format!("S3 签名头无效：{e}")))?;
        let trimmed = text.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        canonical_headers.push_str(&format!("{name}:{trimmed}\n"));
    }
    let canonical_request = format!(
        "{method}\n{}\n{}\n{canonical_headers}\n{signed}\n{payload_hash}",
        uri.path(),
        uri.query().unwrap_or("")
    );
    let scope = format!("{date}/{}/s3/aws4_request", target.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let (access_key, secret_key) = credentials;
    let date_key = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), &date);
    let region_key = hmac_sha256(&date_key, &target.region);
    let service_key = hmac_sha256(&region_key, "s3");
    let signing_key = hmac_sha256(&service_key, "aws4_request");
    let signature = hex::encode(hmac_sha256(&signing_key, &string_to_sign));
    let mut auth = HeaderValue::from_str(&format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope},SignedHeaders={signed},Signature={signature}"))
        .map_err(|e| SyncError::Storage(format!("S3 访问密钥标识无法用于请求头：{e}")))?;
    auth.set_sensitive(true);
    headers.push((header::AUTHORIZATION, auth));
    Ok(SignedS3Request {
        uri,
        headers,
        canonical_request,
        string_to_sign,
    })
}

fn create_bucket_payload(target: &NormalizedSyncTarget) -> (Bytes, Vec<(HeaderName, HeaderValue)>) {
    let region = &target.region;
    if matches!(
        target.provider,
        SyncProviderKind::GenericS3 | SyncProviderKind::QiniuKodo
    ) && !region.is_empty()
        && !region.eq_ignore_ascii_case("us-east-1")
        && !region.eq_ignore_ascii_case("auto")
    {
        let escaped_region = region
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;");
        let xml = format!(
            r#"<CreateBucketConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LocationConstraint>{escaped_region}</LocationConstraint></CreateBucketConfiguration>"#
        );
        (
            Bytes::from(xml),
            vec![(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/xml"),
            )],
        )
    } else {
        (Bytes::new(), Vec::new())
    }
}

pub struct S3Backend {
    target: NormalizedSyncTarget,
    http: SyncHttpClient,
    access_key: String,
    secret_key: Zeroizing<String>,
}

impl S3Backend {
    pub(super) fn new(
        target: NormalizedSyncTarget,
        http: SyncHttpClient,
        access_key: &str,
        secret_key: &str,
    ) -> Self {
        Self {
            target,
            http,
            access_key: access_key.into(),
            secret_key: Zeroizing::new(secret_key.into()),
        }
    }

    async fn request(
        &self,
        method: Method,
        object: Option<&str>,
        query: &[(&str, &str)],
        body: Bytes,
        condition: &PutCondition,
        extra_headers: &[(HeaderName, HeaderValue)],
    ) -> Result<HttpResponse, SyncError> {
        let signed = sign_s3_v4_request(
            &self.target,
            &method,
            object,
            query,
            &body,
            condition,
            extra_headers,
            (&self.access_key, &self.secret_key),
            Utc::now(),
        )?;
        self.http
            .send(method, signed.uri, signed.headers, body, DEFAULT_TIMEOUT)
            .await
    }

    pub async fn ensure_ready(&self) -> Result<(), SyncError> {
        self.list("snapshots/", true).await?;
        Ok(())
    }

    pub(super) async fn create_bucket(&self) -> Result<(), SyncError> {
        let (body, headers) = create_bucket_payload(&self.target);
        let response = match self
            .request(Method::PUT, None, &[], body, &PutCondition::Any, &headers)
            .await
        {
            Ok(response) => response,
            Err(err @ SyncError::Network(_)) => {
                return self.ensure_ready().await.map_err(|_| err);
            }
            Err(err) => return Err(err),
        };
        match response.require(&self.target, PUT_SUCCESS) {
            Ok(()) | Err(HttpFailure::BucketAlreadyOwnedByYou) => Ok(()),
            Err(HttpFailure::Other(SyncError::AuthFailed(msg))) => {
                Err(SyncError::AuthFailed(format!(
                    "存储桶「{}」不存在，且自动创建存储桶被拒绝（请确认密钥具备 CreateBucket 权限，或该桶名未被其他账号占用）：{msg}",
                    self.target.bucket
                )))
            }
            Err(err) => Err(err.into()),
        }
    }

    pub async fn get_object(
        &self,
        rel_path: &str,
    ) -> Result<Option<(Bytes, Option<String>)>, SyncError> {
        self.request(
            Method::GET,
            Some(rel_path),
            &[],
            Bytes::new(),
            &PutCondition::Any,
            &[],
        )
        .await?
        .object(&self.target)
    }

    pub(super) async fn try_put(
        &self,
        rel_path: &str,
        body: Bytes,
        cond: &PutCondition,
    ) -> Result<Option<String>, HttpFailure> {
        let response = self
            .request(Method::PUT, Some(rel_path), &[], body, cond, &[])
            .await?;
        response.require(&self.target, PUT_SUCCESS)?;
        Ok(response.etag()?)
    }

    pub async fn put_object(
        &self,
        rel_path: &str,
        body: Bytes,
        cond: PutCondition,
    ) -> Result<Option<String>, SyncError> {
        Ok(self.try_put(rel_path, body, &cond).await?)
    }

    pub async fn delete_object(&self, rel_path: &str) -> Result<(), SyncError> {
        self.request(
            Method::DELETE,
            Some(rel_path),
            &[],
            Bytes::new(),
            &PutCondition::Any,
            &[],
        )
        .await?
        .deleted(&self.target, &[StatusCode::OK, StatusCode::NO_CONTENT])
    }

    pub async fn list_objects(&self, rel_prefix: &str) -> Result<Vec<RemoteObjectMeta>, SyncError> {
        self.list(rel_prefix, false).await
    }

    async fn list(
        &self,
        rel_prefix: &str,
        probe: bool,
    ) -> Result<Vec<RemoteObjectMeta>, SyncError> {
        let prefix = self.target.object_key(rel_prefix)?;
        let mut objects = Vec::new();
        let mut seen = HashSet::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", &prefix)];
            if probe {
                query.push(("max-keys", "1"));
            }
            if let Some(t) = &token {
                query.push(("continuation-token", t));
            }
            let response = self
                .request(
                    Method::GET,
                    None,
                    &query,
                    Bytes::new(),
                    &PutCondition::Any,
                    &[],
                )
                .await?;
            response.require(&self.target, &[StatusCode::OK])?;
            let doc = xml_document(&response.body)?;
            let root = doc.root_element();
            if root.tag_name().name() != "ListBucketResult" {
                return Err(SyncError::Storage(
                    "S3 列表响应缺少 ListBucketResult 根元素".into(),
                ));
            }
            for entry in root
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Contents")
            {
                let key = child_text(entry, "Key")
                    .ok_or_else(|| SyncError::Storage("S3 文件列表缺少对象键".into()))?;
                if !key.starts_with(&prefix) || key.ends_with('/') {
                    continue;
                }
                let rel_path = self
                    .target
                    .relative_key(key)
                    .expect("key starts with the requested prefix");
                let size = child_text(entry, "Size")
                    .ok_or_else(|| SyncError::Storage("S3 文件列表缺少对象大小".into()))?
                    .trim()
                    .parse()
                    .map_err(|e| SyncError::Storage(format!("S3 对象大小无效：{e}")))?;
                objects.push(RemoteObjectMeta {
                    rel_path: rel_path.to_owned(),
                    size,
                    etag: child_text(entry, "ETag").map(str::to_owned),
                });
            }
            match child_text(root, "IsTruncated").map(str::trim) {
                Some("false") => break,
                Some("true") if probe => break,
                Some("true") => {}
                _ => {
                    return Err(SyncError::Storage(
                        "S3 文件列表缺少有效的分页标记 IsTruncated".into(),
                    ));
                }
            }
            let next = child_text(root, "NextContinuationToken")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| SyncError::Storage("S3 列表已截断，但缺少下一页令牌".into()))?;
            if !seen.insert(next.to_owned()) {
                return Err(SyncError::Storage("S3 列表重复返回同一分页令牌".into()));
            }
            token = Some(next.to_owned());
        }
        Ok(objects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{
        backend::build_sync_client,
        http_client::test_http::{DropResponse, Server, reply},
        model::{SyncBackendSecret, SyncConfig},
    };
    use http::{Request, Response};
    use std::sync::{Arc, Mutex};

    const AK: &str = "AKIAIOSFODNN7EXAMPLE";
    const SK: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    fn config(endpoint: &str) -> SyncConfig {
        SyncConfig {
            provider: SyncProviderKind::GenericS3,
            endpoint: endpoint.into(),
            bucket: "bucket".into(),
            region: "us-east-1".into(),
            remote_prefix: "目 录".into(),
            username_or_access_key: AK.into(),
            path_style: true,
            ..Default::default()
        }
    }

    // AWS S3, Signature Calculations for the Authorization Header, "Get Bucket (List Objects)".
    #[test]
    fn aws_published_list_objects_vector_and_custom_port() {
        let now: DateTime<Utc> = "2013-05-24T00:00:00Z".parse().unwrap();
        let aws = SyncConfig {
            bucket: "examplebucket".into(),
            path_style: false,
            ..config("https://s3.amazonaws.com")
        };
        let signed = sign_s3_v4_request(
            &NormalizedSyncTarget::new(&aws).unwrap(),
            &Method::GET,
            None,
            &[("prefix", "J"), ("max-keys", "2")],
            &[],
            &PutCondition::Any,
            &[],
            (AK, SK),
            now,
        )
        .unwrap();
        assert_eq!(
            signed.uri.to_string(),
            "https://examplebucket.s3.amazonaws.com/?max-keys=2&prefix=J"
        );
        let names = "host;x-amz-content-sha256;x-amz-date";
        assert_eq!(
            signed.canonical_request,
            format!(
                "GET\n/\nmax-keys=2&prefix=J\nhost:examplebucket.s3.amazonaws.com\nx-amz-content-sha256:{EMPTY}\nx-amz-date:20130524T000000Z\n\n{names}\n{EMPTY}"
            )
        );
        assert_eq!(
            signed.string_to_sign,
            "AWS4-HMAC-SHA256\n20130524T000000Z\n20130524/us-east-1/s3/aws4_request\ndf57d21db20da04d7fa30298dd4488ba3a2b47ca3a489c74750e0f1e7df1b9b7"
        );
        let authorization = |s: &SignedS3Request| {
            s.headers
                .iter()
                .find(|(k, _)| *k == header::AUTHORIZATION)
                .unwrap()
                .1
                .to_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            authorization(&signed),
            format!(
                "AWS4-HMAC-SHA256 Credential={AK}/20130524/us-east-1/s3/aws4_request,SignedHeaders={names},Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            )
        );

        let stored = SyncConfig {
            bucket: "my-first-bucket".into(),
            ..config("https://s3.stored.cloud")
        };
        let signed = sign_s3_v4_request(
            &NormalizedSyncTarget::new(&stored).unwrap(),
            &Method::PUT,
            None,
            &[],
            &[],
            &PutCondition::Any,
            &[],
            (AK, SK),
            now,
        )
        .unwrap();
        assert_eq!(
            signed.uri.to_string(),
            "https://s3.stored.cloud/my-first-bucket"
        );
        assert_eq!(
            authorization(&signed).split_once(",Signature=").unwrap().1,
            "15a5da993256ecec52991b2723bed33ef08868c557043d6315bc62cd3a5e941d"
        );

        let signed = sign_s3_v4_request(
            &NormalizedSyncTarget::new(&config("http://127.0.0.1:9000")).unwrap(),
            &Method::PUT,
            Some("a+b%.txt"),
            &[("z", "/"), ("a", "z"), ("a", "中"), ("a", " ")],
            br#"{"hello":"world"}"#,
            &PutCondition::IfMatch("\"v1\"".into()),
            &[],
            (AK, SK),
            now,
        )
        .unwrap();
        let hash = "93a23971a914e5eacbf0a8d25154cda309c3c1c72fbb9914d47c60f3cb681588";
        let names = "host;if-match;x-amz-content-sha256;x-amz-date";
        assert_eq!(
            signed.canonical_request,
            format!(
                "PUT\n/bucket/%E7%9B%AE%20%E5%BD%95/a%2Bb%25.txt\na=%20&a=%E4%B8%AD&a=z&z=%2F\nhost:127.0.0.1:9000\nif-match:\"v1\"\nx-amz-content-sha256:{hash}\nx-amz-date:20130524T000000Z\n\n{names}\n{hash}"
            )
        );
        assert!(
            signed
                .string_to_sign
                .ends_with("21c8d02ea99c1a86374fd9a0af18488379206fcad2774a847212b0ffa2324752")
        );
        assert_eq!(
            authorization(&signed),
            format!(
                "AWS4-HMAC-SHA256 Credential={AK}/20130524/us-east-1/s3/aws4_request,SignedHeaders={names},Signature=35c858a099cd8d7fb1478b840af9bf29dc28b9ac10cbda6ad245c981992e94c9"
            )
        );
    }

    // Verify the received request independently of the client's normalized target and signer.
    fn valid_signature(r: &Request<Bytes>, region: &str) -> bool {
        let h = r.headers();
        assert!(
            !h.contains_key("x-amz-checksum-crc32") && !h.contains_key(header::TRANSFER_ENCODING)
        );
        let stamp = h["x-amz-date"].to_str().unwrap();
        let hash = hex::encode(Sha256::digest(r.body()));
        let auth = h[header::AUTHORIZATION].to_str().unwrap();
        let (credential, signature) = auth.split_once(",Signature=").unwrap();
        let (credential, names) = credential.split_once(",SignedHeaders=").unwrap();
        let scope = format!("{}/{region}/s3/aws4_request", &stamp[..8]);
        let signed: Vec<_> = names.split(';').collect();
        for name in [
            "content-type",
            "host",
            "if-match",
            "if-none-match",
            "x-amz-date",
            "x-amz-content-sha256",
        ] {
            if h.contains_key(name) != signed.contains(&name) {
                return false;
            }
        }
        let headers: String = signed
            .iter()
            .map(|n| format!("{n}:{}\n", h[*n].to_str().unwrap()))
            .collect();
        let canonical = format!(
            "{}\n{}\n{}\n{headers}\n{names}\n{hash}",
            r.method(),
            r.uri().path(),
            r.uri().query().unwrap_or("")
        );
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        );
        let mut key = format!("AWS4{SK}").into_bytes();
        for value in [&stamp[..8], region, "s3", "aws4_request", &to_sign] {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
            mac.update(value.as_bytes());
            key = mac.finalize().into_bytes().to_vec();
        }
        credential == format!("AWS4-HMAC-SHA256 Credential={AK}/{scope}")
            && h["x-amz-content-sha256"] == hash
            && h[header::HOST].to_str().unwrap().contains(':')
            && signature == hex::encode(key)
    }

    async fn exercise(tcp: bool) {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let requests = queries.clone();
        let object = Arc::new(Mutex::new(None::<Bytes>));
        let server = Server::start(tcp, move |r| {
            let requests = requests.clone();
            let object = object.clone();
            async move {
                if !valid_signature(&r, "us-east-1") { return reply(403, "<Error><Code>SignatureDoesNotMatch</Code></Error>"); }
                if let Some(query) = r.uri().query() {
                    assert_eq!(r.uri().path(), "/bucket");
                    requests.lock().unwrap().push(query.to_owned());
                    assert!(query.contains("prefix=%E7%9B%AE%20%E5%BD%95%2Fsnapshots%2F"));
                    let next = query.contains("continuation-token=%2B%2F%20%26%3D");
                    let (truncated, name) = if next { ("false", "two") } else { ("true", "one") };
                    return reply(200, format!("<ListBucketResult><IsTruncated>{truncated}</IsTruncated><Contents><Key>目 录/snapshots/{name}</Key><Size>123</Size><ETag>&quot;tag&quot;</ETag></Contents><NextContinuationToken>+/ &amp;=</NextContinuationToken></ListBucketResult>"));
                }
                let path = r.uri().path();
                if path.ends_with("/bucket-error") { return reply(404, "<Error><Code>NoSuchBucket</Code><Message>bucket missing</Message></Error>"); }
                if path.ends_with("/denied") { return reply(403, "<Error><Code>AccessDenied</Code><Message>bad policy</Message></Error>"); }
                if path.ends_with("/slow") { return Response::builder().status(503).header("retry-after","17").body(Bytes::from_static(b"<Error><Code>SlowDown</Code></Error>")).unwrap(); }
                if path.ends_with("/malformed") { return reply(404, "<Error>"); }
                assert_eq!(path, "/bucket/%E7%9B%AE%20%E5%BD%95/a%20%2B%25");
                let mut value = object.lock().unwrap();
                match *r.method() {
                    Method::PUT if r.headers().contains_key(header::IF_MATCH) => reply(412,"<Error><Code>PreconditionFailed</Code></Error>"),
                    Method::PUT => { *value = Some(r.into_body()); reply(200, "") }
                    Method::GET if value.is_some() => Response::builder().header("etag", "\"raw\"").body(value.clone().unwrap()).unwrap(),
                    Method::DELETE => { *value = None; reply(204,"") }
                    _ => reply(404, "<Error><Code>NoSuchKey</Code></Error>"),
                }
            }
        }).await;
        let backend = build_sync_client(
            &config(&server.endpoint),
            &SyncBackendSecret::password(SK),
            server.http.clone(),
        )
        .unwrap();
        backend.ensure_ready().await.unwrap();
        assert_eq!(queries.lock().unwrap().len(), 1);
        assert!(queries.lock().unwrap()[0].contains("max-keys=1"));
        let files = backend.list_objects("snapshots/").await.unwrap();
        assert_eq!(
            files
                .iter()
                .map(|o| (&*o.rel_path, o.size, o.etag.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("snapshots/one", 123, Some("\"tag\"")),
                ("snapshots/two", 123, Some("\"tag\""))
            ]
        );
        assert_eq!(queries.lock().unwrap().len(), 3);
        let key = "a +%";
        backend
            .put_object(
                key,
                Bytes::from_static(b"object"),
                PutCondition::IfNoneMatchStar,
            )
            .await
            .unwrap();
        assert_eq!(
            backend.get_object(key).await.unwrap(),
            Some((Bytes::from_static(b"object"), Some("\"raw\"".into())))
        );
        assert_eq!(
            backend
                .put_object(key, Bytes::new(), PutCondition::IfMatch("\"bad\"".into()))
                .await
                .unwrap_err(),
            SyncError::PreconditionFailed
        );
        backend.delete_object(key).await.unwrap();
        assert!(backend.get_object(key).await.unwrap().is_none());
        assert!(
            matches!(backend.get_object("bucket-error").await, Err(SyncError::BucketNotFound(s)) if s.contains("NoSuchBucket") && s.contains("bucket missing"))
        );
        assert!(
            matches!(backend.get_object("denied").await, Err(SyncError::AuthFailed(s)) if s.contains("AccessDenied") && s.contains("bad policy"))
        );
        assert!(
            matches!(backend.get_object("slow").await, Err(SyncError::RateLimited { retry_after_secs:Some(17), message }) if message.contains("SlowDown"))
        );
        assert!(
            matches!(backend.get_object("malformed").await, Err(SyncError::Storage(s)) if s.contains("XML"))
        );
    }

    #[tokio::test]
    async fn s3_loopback() {
        exercise(true).await;
    }
    #[tokio::test]
    async fn s3_in_memory_http() {
        exercise(false).await;
    }

    #[tokio::test]
    async fn create_bucket_signs_the_provider_specific_body_and_headers() {
        use SyncProviderKind::*;
        for (provider, region, location) in [
            (GenericS3, "us-east-1", None),
            (GenericS3, "auto", None),
            (GenericS3, "eu-west-1", Some("eu-west-1")),
            (TencentCos, "ap-shanghai", None),
            (AliyunOss, "cn-hangzhou", None),
            (QiniuKodo, "cn-east-1", Some("cn-east-1")),
            (GenericS3, "eu<&>\"'", Some("eu&lt;&amp;&gt;&quot;&apos;")),
        ] {
            let server = Server::start(false, move |r| {
                assert_eq!(r.method(), Method::PUT);
                assert_eq!(r.uri().path(), if provider == GenericS3 { "/bucket" } else { "/" });
                assert!(r.uri().query().is_none());
                assert!(valid_signature(&r, region));
                if let Some(location) = location {
                    assert_eq!(r.headers()[header::CONTENT_TYPE], "application/xml");
                    assert_eq!(
                        r.body().as_ref(),
                        format!(r#"<CreateBucketConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LocationConstraint>{location}</LocationConstraint></CreateBucketConfiguration>"#).as_bytes()
                    );
                } else {
                    assert!(!r.headers().contains_key(header::CONTENT_TYPE));
                    assert!(r.body().is_empty());
                }
                std::future::ready(reply(201, ""))
            }).await;
            let cfg = SyncConfig {
                provider,
                region: region.into(),
                ..config(&server.endpoint)
            };
            let backend =
                build_sync_client(&cfg, &SyncBackendSecret::password(SK), server.http.clone())
                    .unwrap();
            backend.create_s3_bucket().await.unwrap();
        }
    }

    #[tokio::test]
    async fn create_bucket_classifies_service_errors_without_retrying() {
        for (status, code) in [
            (409, "BucketAlreadyOwnedByYou"),
            (409, "BucketAlreadyExists"),
            (403, "AccessDenied"),
            (400, "InvalidLocationConstraint"),
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let received = calls.clone();
            let server = Server::start(false, move |r| {
                received.lock().unwrap().push(r.method().clone());
                std::future::ready(reply(status, format!("<Error><Code>{code}</Code></Error>")))
            })
            .await;
            let backend = build_sync_client(
                &config(&server.endpoint),
                &SyncBackendSecret::password(SK),
                server.http.clone(),
            )
            .unwrap();
            let result = backend.create_s3_bucket().await;
            assert_eq!(*calls.lock().unwrap(), [Method::PUT]);
            match code {
                "BucketAlreadyOwnedByYou" => result.unwrap(),
                "BucketAlreadyExists" => assert!(matches!(
                    result, Err(SyncError::Storage(s)) if s.contains("名称已被其他账号占用") && s.contains(code)
                )),
                "AccessDenied" => assert!(matches!(
                    result, Err(SyncError::AuthFailed(s)) if s.contains("存储桶「bucket」")
                        && s.contains("CreateBucket 权限") && s.contains("其他账号占用") && s.contains(code)
                )),
                _ => assert!(matches!(result, Err(SyncError::Storage(s)) if s.contains(code))),
            }
        }
    }

    #[tokio::test]
    async fn create_bucket_reconciles_a_timeout_or_disconnect_with_one_list() {
        for created in [true, false] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let received = calls.clone();
            let server = Server::start(false, move |r| {
                received.lock().unwrap().push(r.method().clone());
                async move {
                    assert_eq!(r.uri().path(), "/bucket");
                    if r.method() == Method::PUT {
                        if created {
                            // The server created the bucket but never returned the PUT response.
                            return std::future::pending().await;
                        }
                        let mut lost = reply(200, "");
                        lost.extensions_mut().insert(DropResponse);
                        return lost;
                    }
                    assert_eq!(r.method(), Method::GET);
                    assert!(r.uri().query().unwrap().contains("max-keys=1"));
                    if created {
                        reply(
                            200,
                            "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                        )
                    } else {
                        reply(404, "<Error><Code>NoSuchBucket</Code></Error>")
                    }
                }
            })
            .await;
            let backend = build_sync_client(
                &config(&server.endpoint),
                &SyncBackendSecret::password(SK),
                server.http.clone(),
            )
            .unwrap();
            let result = backend.create_s3_bucket().await;
            if created {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(SyncError::Network(_))));
            }
            assert_eq!(*calls.lock().unwrap(), [Method::PUT, Method::GET]);
        }
    }

    #[tokio::test]
    async fn incomplete_or_malformed_list_never_returns_partial_results() {
        for (body, message) in [
            ("<ListBucketResult>", "XML"),
            (
                "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>",
                "缺少下一页令牌",
            ),
            (
                "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>same</NextContinuationToken></ListBucketResult>",
                "重复",
            ),
        ] {
            let server = Server::start(false, move |_| std::future::ready(reply(200, body))).await;
            let backend = build_sync_client(
                &config(&server.endpoint),
                &SyncBackendSecret::password(SK),
                server.http.clone(),
            )
            .unwrap();
            assert!(
                matches!(backend.list_objects("snapshots/").await, Err(SyncError::Storage(s)) if s.contains(message))
            );
        }
    }
}
