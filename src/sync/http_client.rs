use std::{sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use roxmltree::{Document, Node};
use url::{Position, Url};

use super::{
    git::NormalizedGitTarget,
    model::{SyncConfig, SyncError, SyncProviderKind},
};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BODY: usize = 64 * 1024 * 1024;
const URI_RESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

type HttpTransport = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

#[derive(Clone, Default)]
pub struct SyncHttpClient {
    client: Arc<tokio::sync::OnceCell<HttpTransport>>,
    #[cfg(test)]
    test_wire: Option<test_http::Wire>,
}

pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl SyncHttpClient {
    pub fn new() -> Result<Self, SyncError> {
        Ok(Self {
            client: Arc::new(tokio::sync::OnceCell::new_with(Some(Self::transport()?))),
            #[cfg(test)]
            test_wire: None,
        })
    }

    fn transport() -> Result<HttpTransport, SyncError> {
        let native = rustls_native_certs::load_native_certs();
        let mut roots = rustls::RootCertStore::empty();
        if roots.add_parsable_certificates(native.certs).0 == 0 {
            return Err(SyncError::Network(format!(
                "未能加载任何有效的系统根证书：{:?}",
                native.errors
            )));
        }
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| SyncError::Network(format!("初始化 TLS 失败：{e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .build();
        Ok(Client::builder(TokioExecutor::new()).build(connector))
    }

    pub async fn send(
        &self,
        method: Method,
        uri: Uri,
        headers: Vec<(HeaderName, HeaderValue)>,
        body: Bytes,
        timeout: Duration,
    ) -> Result<HttpResponse, SyncError> {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let request = request
            .body(Full::new(body))
            .map_err(|e| SyncError::Storage(format!("构造同步请求失败：{e}")))?;
        tokio::time::timeout(timeout, async {
            let response = self.request(request).await?;
            let (parts, body) = response.into_parts();
            let body = Limited::new(body, MAX_BODY)
                .collect()
                .await
                .map_err(|err| {
                    if err.is::<LengthLimitError>() {
                        SyncError::ResourceLimitExceeded("HTTP 响应体超过 64 MiB".into())
                    } else {
                        SyncError::Network(format!("读取 HTTP 响应体失败：{err}"))
                    }
                })?
                .to_bytes();
            Ok(HttpResponse {
                status: parts.status,
                headers: parts.headers,
                body,
            })
        })
        .await
        .map_err(|_| SyncError::Network(format!("同步请求超时（{} 毫秒）", timeout.as_millis())))?
    }

    async fn request(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<http::Response<hyper::body::Incoming>, SyncError> {
        #[cfg(test)]
        if let Some(wire) = &self.test_wire {
            return wire.exchange(request).await;
        }
        self.client
            .get_or_try_init(|| async { Self::transport() })
            .await?
            .request(request)
            .await
            .map_err(network_error)
    }
}

fn network_error(error: impl std::error::Error) -> SyncError {
    let mut message = format!("HTTP 连接或传输失败：{error}");
    let mut cause = error.source();
    while let Some(e) = cause {
        message.push_str(&format!("：{e}"));
        cause = e.source();
    }
    SyncError::Network(message)
}

pub(super) fn basic_authorization(username: &str, password: &str) -> HeaderValue {
    let encoded = STANDARD.encode(format!("{username}:{password}"));
    let mut value = HeaderValue::from_str(&format!("Basic {encoded}")).expect("Base64 is ASCII");
    value.set_sensitive(true);
    value
}

pub(super) fn encode_component(value: &str) -> String {
    utf8_percent_encode(value, URI_RESERVED).to_string()
}

pub fn encode_uri_path_segments(segments: &[&str]) -> String {
    segments
        .iter()
        .map(|s| encode_component(s))
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn decode_component(value: &str) -> Result<std::borrow::Cow<'_, str>, SyncError> {
    percent_decode_str(value)
        .decode_utf8()
        .map_err(|e| SyncError::Storage(format!("路径编码不是有效的 UTF-8：{e}")))
}

pub(super) fn check_relative_path(path: &str) -> Result<(), SyncError> {
    if path.split('/').any(|s| matches!(s, "." | "..")) {
        return Err(SyncError::Storage(
            "同步对象路径不能包含 . 或 .. 路径段".into(),
        ));
    }
    Ok(())
}

/// Endpoint segments are already URL-escaped. Object keys and query values are raw UTF-8.
#[derive(Debug, Clone, Eq)]
pub struct NormalizedSyncTarget {
    base: String,
    key_prefix: String,
    pub provider: SyncProviderKind,
    pub bucket: String,
    pub region: String,
    jianguoyun: bool,
}

impl PartialEq for NormalizedSyncTarget {
    fn eq(&self, other: &Self) -> bool {
        // The normalized base already identifies the S3 bucket. WebDAV ignores that field.
        self.provider == other.provider
            && self.base == other.base
            && self.key_prefix == other.key_prefix
            && self.region == other.region
            && self.jianguoyun == other.jianguoyun
    }
}

pub fn is_same_sync_target(a: &SyncConfig, b: &SyncConfig) -> bool {
    if a.provider != b.provider {
        return false;
    }
    if a.provider.is_git() {
        return match (NormalizedGitTarget::parse(a), NormalizedGitTarget::parse(b)) {
            (Ok(left), Ok(right)) => {
                left == right
                    && left.https_username(&a.username_or_access_key)
                        == right.https_username(&b.username_or_access_key)
            }
            _ => false,
        };
    }
    if a.username_or_access_key.trim() != b.username_or_access_key.trim()
        || (a.provider == SyncProviderKind::GenericS3 && a.path_style != b.path_style)
    {
        return false;
    }
    match (NormalizedSyncTarget::new(a), NormalizedSyncTarget::new(b)) {
        (Ok(ta), Ok(tb)) => ta == tb,
        _ => {
            a.endpoint.trim().trim_end_matches('/') == b.endpoint.trim().trim_end_matches('/')
                && a.remote_prefix.trim_matches('/') == b.remote_prefix.trim_matches('/')
                && a.region.trim() == b.region.trim()
                && a.bucket.trim() == b.bucket.trim()
        }
    }
}

impl NormalizedSyncTarget {
    pub fn new(config: &SyncConfig) -> Result<Self, SyncError> {
        use SyncProviderKind::*;
        let provider = config.provider;
        let prefix = config.remote_prefix.trim_matches('/');
        if provider == JianguoyunWebDav && prefix.trim().is_empty() {
            return Err(SyncError::Storage(
                "坚果云不支持直接写入 /dav/ 根目录，请填写同步子文件夹（如 MicaTerm）".into(),
            ));
        }
        check_relative_path(prefix)?;
        let bucket = config.bucket.trim();
        if provider.is_s3() && bucket.is_empty() {
            return Err(SyncError::Storage("请填写对象存储桶名称".into()));
        }
        let region = config.region.trim();
        let mut region = match provider {
            AliyunOss => region.strip_prefix("oss-").unwrap_or(region),
            QiniuKodo => region.strip_prefix("s3-").unwrap_or(region),
            GenericS3 if region.is_empty() => "us-east-1",
            _ => region,
        }
        .to_owned();
        let endpoint = match (config.endpoint.trim(), provider) {
            ("", JianguoyunWebDav) => provider.default_endpoint().to_owned(),
            ("", TencentCos | AliyunOss | QiniuKodo) if region.is_empty() => {
                return Err(SyncError::Storage("请填写云存储地域或服务端点".into()));
            }
            ("", GenericS3) => format!("https://s3.{region}.amazonaws.com"),
            ("", TencentCos) => format!("https://cos.{region}.myqcloud.com"),
            ("", AliyunOss) => format!("https://oss-{region}.aliyuncs.com"),
            ("", QiniuKodo) => format!("https://s3.{region}.qiniucs.com"),
            (s, _) => s.to_owned(),
        };
        let mut url = Url::parse(&endpoint)
            .map_err(|e| SyncError::Storage(format!("同步端点 URL 无效：{e}")))?;
        if !matches!(url.scheme(), "https" | "http")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(SyncError::Storage(
                "同步端点须为包含主机名的 HTTP 或 HTTPS 地址，且不能含用户凭据、查询参数或片段"
                    .into(),
            ));
        }
        let path_style = provider == GenericS3 && config.path_style;
        let host = url.host_str().expect("validated HTTP host");
        let jianguoyun = host == "jianguoyun.com" || host.ends_with(".jianguoyun.com");
        if provider.is_s3() && !path_style {
            let prefix = format!("{}.", bucket.to_ascii_lowercase());
            let service = host.strip_prefix(&prefix).unwrap_or(host);
            if region.is_empty() {
                let (start, end) = match provider {
                    TencentCos => ("cos.", ".myqcloud.com"),
                    AliyunOss => ("oss-", ".aliyuncs.com"),
                    QiniuKodo => ("s3.", ".qiniucs.com"),
                    _ => unreachable!(),
                };
                region = service
                    .strip_prefix(start)
                    .and_then(|s| s.strip_suffix(end))
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::Storage("请填写对象存储签名地域".into()))?
                    .into();
            }
            let bucket_host = format!("{prefix}{service}");
            url.set_host(Some(&bucket_host))
                .map_err(|e| SyncError::Storage(format!("存储桶域名无效：{e}")))?;
        }
        let mut base = url[..Position::BeforePath].to_owned();
        let path = url.path().trim_end_matches('/');
        for segment in path.split('/').skip(1) {
            base.push('/');
            base.push_str(&encode_component(&decode_component(segment)?));
        }
        if path_style {
            base.push('/');
            base.push_str(&encode_component(bucket));
        } else if path.is_empty() {
            base.push('/');
        }
        let key_prefix = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        Ok(Self {
            base,
            key_prefix,
            provider,
            bucket: bucket.to_owned(),
            region,
            jianguoyun,
        })
    }

    pub(super) fn object_key(&self, relative: &str) -> Result<String, SyncError> {
        check_relative_path(relative)?;
        Ok(format!("{}{relative}", self.key_prefix))
    }

    pub(super) fn relative_key<'a>(&self, key: &'a str) -> Option<&'a str> {
        key.strip_prefix(&self.key_prefix)
    }

    fn uri(&self, key: &str, query: &[(&str, &str)]) -> Result<Uri, SyncError> {
        let segments: Vec<_> = key.split('/').collect();
        let base = self.base.trim_end_matches('/');
        Self::append_sorted_query(
            format!("{base}/{}", encode_uri_path_segments(&segments)),
            query,
        )
    }

    fn append_sorted_query(mut value: String, query: &[(&str, &str)]) -> Result<Uri, SyncError> {
        let mut query: Vec<_> = query
            .iter()
            .map(|(k, v)| (encode_component(k), encode_component(v)))
            .collect();
        query.sort_unstable();
        for (i, (k, v)) in query.into_iter().enumerate() {
            value.push(if i == 0 { '?' } else { '&' });
            value.push_str(&k);
            value.push('=');
            value.push_str(&v);
        }
        value
            .parse()
            .map_err(|e| SyncError::Storage(format!("无法构造同步对象地址：{e}")))
    }

    pub fn object_uri(&self, relative: &str) -> Result<Uri, SyncError> {
        self.uri(&self.object_key(relative)?, &[])
    }

    pub fn bucket_uri(&self, query: &[(&str, &str)]) -> Result<Uri, SyncError> {
        Self::append_sorted_query(self.base.clone(), query)
    }

    pub(super) fn s3_uri(
        &self,
        object: Option<&str>,
        query: &[(&str, &str)],
    ) -> Result<Uri, SyncError> {
        match object {
            Some(path) => self.uri(&self.object_key(path)?, query),
            None => self.bucket_uri(query),
        }
    }

    pub(super) fn collection_uris(&self) -> Result<Vec<Uri>, SyncError> {
        let key = self.object_key("snapshots/")?;
        key.match_indices('/')
            .map(|(i, _)| self.uri(&key[..=i], &[]))
            .collect()
    }

    pub(super) fn dav_listing(&self, prefix: &str) -> Result<(String, Uri, Url), SyncError> {
        let mut directory = prefix.trim_end_matches('/').to_owned();
        if !directory.is_empty() {
            directory.push('/');
        }
        let uri = self.object_uri(&directory)?;
        let href_base = Url::parse(&uri.to_string())
            .map_err(|e| SyncError::Storage(format!("WebDAV 目录地址无效：{e}")))?;
        Ok((directory, uri, href_base))
    }

    pub(super) fn dav_is_self_directory(directory: &Url, href: &str) -> Result<bool, SyncError> {
        let resolved = directory
            .join(href)
            .map_err(|e| SyncError::Storage(format!("WebDAV 返回了无效的 href：{e}")))?;
        Ok(decode_component(resolved.path().trim_end_matches('/'))?
            == decode_component(directory.path().trim_end_matches('/'))?)
    }

    pub(super) fn dav_child_name(directory: &Url, href: &str) -> Result<Option<String>, SyncError> {
        let child = directory
            .join(href)
            .map_err(|e| SyncError::Storage(format!("WebDAV 返回了无效的 href：{e}")))?;
        let Some((parent, name)) = child.path().rsplit_once('/') else {
            return Ok(None);
        };
        if name.is_empty()
            || decode_component(parent)?
                != decode_component(directory.path().trim_end_matches('/'))?
        {
            return Ok(None);
        }
        let name = decode_component(name)?;
        Ok((!name.contains('/')).then(|| name.into_owned()))
    }
}

pub(super) fn xml_document(bytes: &[u8]) -> Result<Document<'_>, SyncError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| SyncError::Storage(format!("XML 响应编码无效：{e}")))?;
    Document::parse(text).map_err(|e| SyncError::Storage(format!("解析云存储 XML 响应失败：{e}")))
}

pub(super) fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
}

pub(super) fn child_text<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    child(node, name).and_then(|n| n.text())
}

pub(super) enum HttpFailure {
    MissingObject(String),
    BucketAlreadyOwnedByYou,
    UnsupportedCondition(String),
    Other(SyncError),
}

impl From<SyncError> for HttpFailure {
    fn from(error: SyncError) -> Self {
        Self::Other(error)
    }
}

impl From<HttpFailure> for SyncError {
    fn from(failure: HttpFailure) -> Self {
        match failure {
            HttpFailure::MissingObject(message) => Self::NotFound(message),
            HttpFailure::BucketAlreadyOwnedByYou => Self::Storage("存储桶已归属当前账号".into()),
            HttpFailure::UnsupportedCondition(message) => Self::Storage(message),
            HttpFailure::Other(error) => error,
        }
    }
}

impl HttpResponse {
    pub(super) fn require(
        &self,
        target: &NormalizedSyncTarget,
        accepted: &[StatusCode],
    ) -> Result<(), HttpFailure> {
        if accepted.contains(&self.status) {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&self.body);
        let xml = (!target.provider.is_webdav()
            && (text.trim_start().starts_with('<')
                || self
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.contains("xml")))
            && !self.body.is_empty())
        .then(|| xml_document(&self.body))
        .transpose();
        let root = xml
            .as_ref()
            .ok()
            .and_then(|d| d.as_ref())
            .map(Document::root_element);
        let code = root.and_then(|n| child_text(n, "Code")).unwrap_or("");
        let named_header =
            root.and_then(|n| child_text(n, "Header").or_else(|| child_text(n, "ArgumentName")));
        let condition_header = named_header.is_none_or(|h| {
            h.eq_ignore_ascii_case("if-match") || h.eq_ignore_ascii_case("if-none-match")
        });
        let detail = match &xml {
            Err(e) => e.to_string(),
            Ok(_) => root
                .and_then(|n| child_text(n, "Message"))
                .unwrap_or(text.trim())
                .chars()
                .take(512)
                .collect(),
        };
        let message = format!("服务器返回 HTTP {} {code} {detail}", self.status);
        let status = self.status.as_u16();
        let error = match (status, code) {
            (_, "NoSuchBucket") => SyncError::BucketNotFound(message),
            (_, "BucketAlreadyOwnedByYou") => return Err(HttpFailure::BucketAlreadyOwnedByYou),
            (_, "BucketAlreadyExists") => SyncError::Storage(format!(
                "该存储桶名称已被其他账号占用（对象存储桶名全局唯一），请更换更具唯一性的名称：{message}"
            )),
            (401 | 403, _)
            | (_, "SignatureDoesNotMatch" | "AccessDenied" | "InvalidAccessKeyId") => {
                let hint = if target.jianguoyun && target.provider.is_webdav() {
                    "坚果云鉴权失败：请使用「账户信息 -> 安全选项 -> 第三方应用管理」生成的应用密码，而非登录密码。"
                } else {
                    ""
                };
                SyncError::AuthFailed(format!("{hint}{message}"))
            }
            (412, _) | (_, "PreconditionFailed" | "ConditionalRequestConflict") => {
                SyncError::PreconditionFailed
            }
            (429 | 503, _) | (_, "SlowDown" | "Throttling") => self.rate_limited(message),
            _ if xml.is_err() => SyncError::Storage(message),
            (404, "" | "NoSuchKey" | "NotFound") => {
                return Err(HttpFailure::MissingObject(message));
            }
            (404, _) => SyncError::NotFound(message),
            (501, "" | "NotImplemented" | "UnsupportedHeader") if condition_header => {
                return Err(HttpFailure::UnsupportedCondition(message));
            }
            (400, _) => {
                let lower = text.to_ascii_lowercase();
                if condition_header
                    && (matches!(code, "NotImplemented" | "UnsupportedHeader")
                        || (["if-match", "if-none-match", "conditional", "precondition"]
                            .iter()
                            .any(|s| lower.contains(s))
                            && ["not supported", "unsupported", "not implemented"]
                                .iter()
                                .any(|s| lower.contains(s))))
                {
                    return Err(HttpFailure::UnsupportedCondition(message));
                }
                SyncError::Storage(message)
            }
            _ => SyncError::Storage(message),
        };
        Err(error.into())
    }

    pub(super) fn rate_limited(&self, message: String) -> SyncError {
        let retry_after_secs = self
            .headers
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                s.parse().ok().or_else(|| {
                    chrono::DateTime::parse_from_rfc2822(s)
                        .ok()
                        .map(|d| (d.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
                })
            });
        SyncError::RateLimited {
            retry_after_secs,
            message,
        }
    }

    pub(super) fn etag(&self) -> Result<Option<String>, SyncError> {
        self.headers
            .get(header::ETAG)
            .map(|v| {
                v.to_str()
                    .map(str::to_owned)
                    .map_err(|e| SyncError::Storage(format!("服务器返回了无效的 ETag：{e}")))
            })
            .transpose()
    }

    pub(super) fn object(
        self,
        target: &NormalizedSyncTarget,
    ) -> Result<Option<(Bytes, Option<String>)>, SyncError> {
        match self.require(target, &[StatusCode::OK]) {
            Ok(()) => {
                let etag = self.etag()?;
                Ok(Some((self.body, etag)))
            }
            Err(HttpFailure::MissingObject(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn deleted(
        &self,
        target: &NormalizedSyncTarget,
        accepted: &[StatusCode],
    ) -> Result<(), SyncError> {
        match self.require(target, accepted) {
            Ok(()) | Err(HttpFailure::MissingObject(_)) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/support/http1.rs"]
mod http1;

#[cfg(test)]
pub(crate) mod test_http {
    use super::http1::serve;
    pub use super::http1::{DropResponse, reply};
    use super::*;
    use http::Response;
    use hyper_util::rt::TokioIo;
    use tokio::{
        io::{AsyncRead, AsyncWrite, DuplexStream},
        net::TcpListener,
        sync::mpsc,
        task::{JoinHandle, JoinSet},
    };

    #[derive(Clone)]
    pub(super) enum Wire {
        Memory(mpsc::UnboundedSender<DuplexStream>),
        Loopback(std::net::SocketAddr),
    }

    impl Wire {
        pub(super) async fn exchange(
            &self,
            req: Request<Full<Bytes>>,
        ) -> Result<http::Response<hyper::body::Incoming>, SyncError> {
            match self {
                Self::Memory(wire) => {
                    let (local, peer) = tokio::io::duplex(16384);
                    wire.send(peer).unwrap();
                    exchange(local, req).await
                }
                Self::Loopback(addr) => {
                    exchange(
                        tokio::net::TcpStream::connect(addr)
                            .await
                            .map_err(network_error)?,
                        req,
                    )
                    .await
                }
            }
        }
    }

    async fn exchange(
        local: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        mut req: Request<Full<Bytes>>,
    ) -> Result<http::Response<hyper::body::Incoming>, SyncError> {
        let host = HeaderValue::from_str(req.uri().authority().unwrap().as_str()).unwrap();
        req.headers_mut().entry(header::HOST).or_insert(host);
        *req.uri_mut() = req
            .uri()
            .path_and_query()
            .unwrap()
            .as_str()
            .parse()
            .unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(local))
            .await
            .map_err(network_error)?;
        tokio::spawn(connection);
        sender.send_request(req).await.map_err(network_error)
    }

    pub struct Server {
        pub http: SyncHttpClient,
        pub endpoint: String,
        task: JoinHandle<()>,
    }

    impl Server {
        // Route a branded Host to the same test server without consulting public DNS.
        pub fn aliased_client(&self) -> SyncHttpClient {
            let mut http = self.http.clone();
            if http.test_wire.is_none() {
                http.test_wire = Some(Wire::Loopback(
                    self.endpoint
                        .strip_prefix("http://")
                        .unwrap()
                        .parse()
                        .unwrap(),
                ));
            }
            http
        }

        pub async fn start<F, Fut>(tcp: bool, handler: F) -> Self
        where
            F: Fn(Request<Bytes>) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Response<Bytes>> + Send + 'static,
        {
            let mut http = SyncHttpClient::new().unwrap();
            let handler = Arc::new(handler);
            let (wire, mut peers) = mpsc::unbounded_channel::<DuplexStream>();
            let listener = if tcp {
                Some(
                    TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("绑定本地 TCP 回环测试端口"),
                )
            } else {
                None
            };
            let endpoint = match &listener {
                Some(l) => format!("http://{}", l.local_addr().unwrap()),
                None => {
                    http.test_wire = Some(Wire::Memory(wire));
                    "http://sync.test:9000".into()
                }
            };
            let task = tokio::spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        result = connections.join_next(), if !connections.is_empty() => { result.unwrap().unwrap(); }
                        stream = async { listener.as_ref().unwrap().accept().await.unwrap().0 }, if listener.is_some() => {
                            connections.spawn(serve(stream, handler.clone()));
                        }
                        Some(stream) = peers.recv(), if listener.is_none() => {
                            connections.spawn(serve(stream, handler.clone()));
                        }
                    }
                }
            });
            Self {
                http,
                endpoint,
                task,
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SyncProviderKind::*;

    #[tokio::test]
    async fn timeout_and_response_body_limit_remain_distinct_errors() {
        let server = test_http::Server::start(false, |r| async move {
            if r.uri().path() == "/wait" {
                std::future::pending::<()>().await;
            }
            test_http::reply(200, vec![0; MAX_BODY + 1])
        })
        .await;
        let get = |path, timeout| {
            server.http.send(
                Method::GET,
                format!("{}{path}", server.endpoint).parse().unwrap(),
                vec![],
                Bytes::new(),
                timeout,
            )
        };
        assert!(
            matches!(get("/wait", Duration::from_millis(15)).await, Err(SyncError::Network(s)) if s.contains("超时"))
        );
        assert!(
            matches!(get("/large", DEFAULT_TIMEOUT).await, Err(SyncError::ResourceLimitExceeded(s)) if s.contains("64 MiB"))
        );
    }

    #[test]
    fn target_identity_uses_normalized_location_account_and_addressing() {
        let a = SyncConfig::default();
        let mut b = SyncConfig {
            endpoint: String::new(),
            remote_prefix: format!("/{}/", a.remote_prefix),
            ..a.clone()
        };
        assert!(is_same_sync_target(&a, &b));
        b.endpoint = a.endpoint.trim_end_matches('/').into();
        b.bucket = "unused-webdav-field".into();
        assert!(is_same_sync_target(&a, &b));
        b.username_or_access_key = "another-user".into();
        assert!(!is_same_sync_target(&a, &b));

        let s3 = SyncConfig {
            provider: GenericS3,
            bucket: "bucket".into(),
            endpoint: String::new(),
            path_style: false,
            ..a
        };
        let mut other = s3.clone();
        other.bucket = " BUCKET ".into();
        assert!(is_same_sync_target(&s3, &other));
        other.path_style = true;
        assert!(!is_same_sync_target(&s3, &other));
    }

    #[test]
    fn cloud_targets_and_rfc3986_segments() {
        let mut c = SyncConfig {
            remote_prefix: "/文 件/#%/".into(),
            ..Default::default()
        };
        c.endpoint.clear();
        assert_eq!(
            NormalizedSyncTarget::new(&c)
                .unwrap()
                .object_uri("a+b~")
                .unwrap()
                .to_string(),
            "https://dav.jianguoyun.com/dav/%E6%96%87%20%E4%BB%B6/%23%25/a%2Bb~"
        );
        c.remote_prefix = "///".into();
        assert_eq!(
            NormalizedSyncTarget::new(&c).unwrap_err(),
            SyncError::Storage(
                "坚果云不支持直接写入 /dav/ 根目录，请填写同步子文件夹（如 MicaTerm）".into()
            )
        );
        c.bucket = "mybkt-1250000000".into();
        c.path_style = true;
        for (provider, region, canonical_region, service) in [
            (
                TencentCos,
                "ap-shanghai",
                "ap-shanghai",
                "cos.ap-shanghai.myqcloud.com",
            ),
            (
                AliyunOss,
                "cn-hangzhou",
                "cn-hangzhou",
                "oss-cn-hangzhou.aliyuncs.com",
            ),
            (
                AliyunOss,
                "oss-cn-hangzhou",
                "cn-hangzhou",
                "oss-cn-hangzhou.aliyuncs.com",
            ),
            (
                QiniuKodo,
                "cn-east-1",
                "cn-east-1",
                "s3.cn-east-1.qiniucs.com",
            ),
            (
                QiniuKodo,
                "s3-cn-east-1",
                "cn-east-1",
                "s3.cn-east-1.qiniucs.com",
            ),
        ] {
            c.provider = provider;
            c.region = region.into();
            let expected = format!("https://{}.{service}", c.bucket);
            for endpoint in ["".into(), format!("https://{service}"), expected.clone()] {
                c.endpoint = endpoint;
                let target = NormalizedSyncTarget::new(&c).unwrap();
                assert_eq!(target.region, canonical_region);
                assert_eq!(
                    target.bucket_uri(&[]).unwrap().to_string(),
                    format!("{expected}/")
                );
                assert_eq!(
                    target.object_uri("manifest.json").unwrap().to_string(),
                    format!("{expected}/manifest.json")
                );
            }
        }
        c.provider = GenericS3;
        c.endpoint = "http://127.0.0.1:9000/base%2Fpart".into();
        c.remote_prefix = "测试".into();
        c.region.clear();
        let target = NormalizedSyncTarget::new(&c).unwrap();
        assert_eq!(target.region, "us-east-1");
        assert_eq!(
            target
                .bucket_uri(&[("prefix", "测/"), ("list-type", "2")])
                .unwrap(),
            "http://127.0.0.1:9000/base%2Fpart/mybkt-1250000000?list-type=2&prefix=%E6%B5%8B%2F"
        );
        assert_eq!(
            target.object_uri("a ?%").unwrap().to_string(),
            "http://127.0.0.1:9000/base%2Fpart/mybkt-1250000000/%E6%B5%8B%E8%AF%95/a%20%3F%25"
        );
    }
}
