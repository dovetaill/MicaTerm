use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use roxmltree::{Document, Node};

use super::{
    backend::{PutCondition, RemoteObjectMeta},
    http_client::{
        DEFAULT_TIMEOUT, HttpFailure, HttpResponse, NormalizedSyncTarget, SyncHttpClient, child,
        child_text, xml_document,
    },
    model::SyncError,
};

const PROPERTIES: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?><propfind xmlns="DAV:"><prop><resourcetype/><getcontentlength/><getetag/></prop></propfind>"#;

pub struct WebDavBackend {
    target: NormalizedSyncTarget,
    http: SyncHttpClient,
    authorization: HeaderValue,
}

impl WebDavBackend {
    pub(super) fn new(
        target: NormalizedSyncTarget,
        http: SyncHttpClient,
        username: &str,
        password: &str,
    ) -> Self {
        let encoded = STANDARD.encode(format!("{username}:{password}"));
        let mut authorization =
            HeaderValue::from_str(&format!("Basic {encoded}")).expect("Base64 is ASCII");
        authorization.set_sensitive(true);
        Self {
            target,
            http,
            authorization,
        }
    }

    async fn request(
        &self,
        method: Method,
        uri: Uri,
        mut headers: Vec<(HeaderName, HeaderValue)>,
        body: Bytes,
    ) -> Result<HttpResponse, SyncError> {
        headers.push((header::AUTHORIZATION, self.authorization.clone()));
        self.http
            .send(method, uri, headers, body, DEFAULT_TIMEOUT)
            .await
    }

    async fn propfind(&self, uri: Uri, depth: &'static str) -> Result<Bytes, SyncError> {
        let response = self
            .request(
                Method::from_bytes(b"PROPFIND").unwrap(),
                uri,
                vec![
                    (
                        HeaderName::from_static("depth"),
                        HeaderValue::from_static(depth),
                    ),
                    (
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/xml; charset=utf-8"),
                    ),
                ],
                Bytes::from_static(PROPERTIES),
            )
            .await?;
        response.require(&self.target, &[StatusCode::MULTI_STATUS, StatusCode::OK])?;
        Ok(response.body)
    }

    pub async fn ensure_ready(&self) -> Result<(), SyncError> {
        for uri in self.target.collection_uris()? {
            let response = self
                .request(
                    Method::from_bytes(b"MKCOL").unwrap(),
                    uri,
                    vec![],
                    Bytes::new(),
                )
                .await?;
            response.require(
                &self.target,
                &[
                    StatusCode::CREATED,
                    StatusCode::METHOD_NOT_ALLOWED,
                    StatusCode::MOVED_PERMANENTLY,
                    StatusCode::FOUND,
                ],
            )?;
        }
        let bytes = self
            .propfind(self.target.object_uri("snapshots/")?, "0")
            .await?;
        let doc = multistatus(&bytes)?;
        let mut last = None;
        for response in elements(doc.root_element(), "response") {
            for node in elements(response, "propstat").chain(std::iter::once(response)) {
                if let Some(line) = child_text(node, "status") {
                    let status = dav_status(line)?;
                    if status == StatusCode::OK {
                        return Ok(());
                    }
                    last = Some(status);
                }
            }
        }
        if let Some(status) = last {
            HttpResponse {
                status,
                headers: Default::default(),
                body: Bytes::new(),
            }
            .require(&self.target, &[StatusCode::OK])?;
        }
        Err(SyncError::Storage("WebDAV 未确认同步目录的读取权限".into()))
    }

    pub async fn get_object(
        &self,
        rel_path: &str,
    ) -> Result<Option<(Bytes, Option<String>)>, SyncError> {
        self.request(
            Method::GET,
            self.target.object_uri(rel_path)?,
            vec![],
            Bytes::new(),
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
        let content_type = if rel_path.ends_with(".json") {
            "application/json"
        } else {
            "application/octet-stream"
        };
        let mut headers = vec![(header::CONTENT_TYPE, HeaderValue::from_static(content_type))];
        headers.extend(cond.header()?);
        let response = self
            .request(
                Method::PUT,
                self.target.object_uri(rel_path)?,
                headers,
                body,
            )
            .await?;
        response.require(
            &self.target,
            &[StatusCode::OK, StatusCode::CREATED, StatusCode::NO_CONTENT],
        )?;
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

    pub async fn list_objects(&self, rel_prefix: &str) -> Result<Vec<RemoteObjectMeta>, SyncError> {
        let (directory, uri, base) = self.target.dav_listing(rel_prefix)?;
        let bytes = self.propfind(uri, "1").await?;
        let doc = multistatus(&bytes)?;
        let mut files = Vec::new();
        for response in elements(doc.root_element(), "response") {
            let href = child_text(response, "href");
            let mut failure = child_text(response, "status")
                .map(dav_status)
                .transpose()?
                .filter(|status| *status != StatusCode::OK);
            let href = match href {
                Some(href) if !NormalizedSyncTarget::dav_is_self_directory(&base, href)? => href,
                _ => {
                    if failure.is_none() {
                        if href.is_none() {
                            return Err(SyncError::Storage("WebDAV 响应缺少 href".into()));
                        }
                        for stat in elements(response, "propstat") {
                            let status = propstat_status(stat)?;
                            if status == StatusCode::OK {
                                failure = None;
                                break;
                            }
                            failure.get_or_insert(status);
                        }
                    }
                    if let Some(status) = failure {
                        HttpResponse {
                            status,
                            headers: HeaderMap::new(),
                            body: Bytes::new(),
                        }
                        .require(&self.target, &[StatusCode::OK])?;
                    }
                    continue;
                }
            };
            if failure.is_some() {
                continue;
            }
            let Some(name) = NormalizedSyncTarget::dav_child_name(&base, href)? else {
                continue;
            };
            let mut length = None;
            let mut etag = None;
            let mut collection = false;
            let mut found = false;
            for stat in elements(response, "propstat") {
                if propstat_status(stat)? != StatusCode::OK {
                    continue;
                }
                let prop = child(stat, "prop")
                    .ok_or_else(|| SyncError::Storage("WebDAV 属性组缺少 prop".into()))?;
                found = true;
                collection |= child(prop, "resourcetype")
                    .and_then(|r| child(r, "collection"))
                    .is_some();
                if let Some(s) = child_text(prop, "getcontentlength") {
                    length = Some(s);
                }
                if let Some(s) = child_text(prop, "getetag") {
                    etag = Some(s.to_owned());
                }
            }
            if found && !collection {
                let size = match length.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => raw.parse().map_err(|e| {
                        SyncError::Storage(format!("WebDAV 文件 {name} 的大小无效：{e}"))
                    })?,
                    None => 0,
                };
                files.push(RemoteObjectMeta {
                    rel_path: format!("{directory}{name}"),
                    size,
                    etag,
                });
            }
        }
        Ok(files)
    }

    pub async fn delete_object(&self, rel_path: &str) -> Result<(), SyncError> {
        self.request(
            Method::DELETE,
            self.target.object_uri(rel_path)?,
            vec![],
            Bytes::new(),
        )
        .await?
        .deleted(&self.target, &[StatusCode::OK, StatusCode::NO_CONTENT])
    }
}

fn multistatus(bytes: &[u8]) -> Result<Document<'_>, SyncError> {
    let doc = xml_document(bytes)?;
    if doc.root_element().tag_name().name() != "multistatus" {
        return Err(SyncError::Storage(
            "WebDAV 响应缺少 multistatus 根元素".into(),
        ));
    }
    Ok(doc)
}

fn elements<'a, 'i>(node: Node<'a, 'i>, tag: &'static str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children()
        .filter(move |n| n.is_element() && n.tag_name().name() == tag)
}

fn dav_status(line: &str) -> Result<StatusCode, SyncError> {
    line.split_ascii_whitespace()
        .nth(1)
        .and_then(|s| StatusCode::from_bytes(s.as_bytes()).ok())
        .ok_or_else(|| SyncError::Storage(format!("WebDAV 属性状态无效：{line}")))
}

fn propstat_status(stat: Node<'_, '_>) -> Result<StatusCode, SyncError> {
    dav_status(
        child_text(stat, "status")
            .ok_or_else(|| SyncError::Storage("WebDAV 属性组缺少状态码".into()))?,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sync::{
        backend::build_sync_client,
        http_client::test_http::{Server, reply},
        model::{SyncBackendSecret, SyncConfig, SyncProviderKind},
    };
    use http::{Request, Response};
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
    };

    #[derive(Default)]
    pub struct Dav {
        pub files: BTreeMap<String, Bytes>,
        pub requests: Vec<(String, String, Option<String>)>,
        pub honor_conditions: bool,
        pub reject_condition: Option<(u16, &'static str)>,
    }

    fn etag(bytes: &[u8]) -> String {
        format!("\"{}\"", hex::encode(Sha256::digest(bytes)))
    }

    pub fn config(endpoint: &str) -> SyncConfig {
        SyncConfig {
            provider: SyncProviderKind::GenericWebDav,
            endpoint: format!("{endpoint}/dav/base%20path/"),
            username_or_access_key: "user".into(),
            remote_prefix: "Mica Term/资料".into(),
            ..Default::default()
        }
    }

    pub fn password() -> SyncBackendSecret {
        SyncBackendSecret {
            password_or_secret_key: "pass".into(),
        }
    }

    impl Dav {
        pub fn respond(&mut self, req: Request<Bytes>) -> Response<Bytes> {
            let path = req.uri().path();
            let h = req.headers();
            let condition = h
                .get(header::IF_MATCH)
                .or_else(|| h.get(header::IF_NONE_MATCH))
                .map(|v| v.to_str().unwrap().to_owned());
            self.requests
                .push((req.method().to_string(), path.into(), condition));
            if h.get(header::AUTHORIZATION)
                .is_none_or(|h| h != "Basic dXNlcjpwYXNz")
            {
                return reply(401, "");
            }
            match req.method().as_str() {
                "MKCOL" => reply(
                    if path.ends_with("snapshots/") {
                        405
                    } else if path.ends_with("Mica%20Term/") {
                        301
                    } else {
                        201
                    },
                    "",
                ),
                "PROPFIND" => {
                    assert!(req.body().windows(14).any(|w| w == b"getcontentleng"));
                    let mut xml = format!(
                        "<v:multistatus xmlns:v='DAV:'><v:response><v:href>{}</v:href><v:propstat><v:status>HTTP/1.1 200 OK</v:status><v:prop><v:resourcetype><v:collection/></v:resourcetype></v:prop></v:propstat></v:response>",
                        path.trim_end_matches('/')
                    );
                    if h["depth"] == "1" {
                        // A relative href, a collection without a trailing slash, and a denied property group.
                        xml.push_str("<v:response><v:href>skip-dir</v:href><v:propstat><v:status>HTTP/1.1 200 OK</v:status><v:prop><v:resourcetype><v:collection/></v:resourcetype></v:prop></v:propstat></v:response><v:response><v:href>denied</v:href><v:propstat><v:status>HTTP/1.1 403 Forbidden</v:status></v:propstat></v:response>");
                        for (key, bytes) in &self.files {
                            if let Some(name) = key.strip_prefix(path)
                                && !name.contains('/')
                            {
                                xml.push_str(&format!("<v:response><v:href>{name}</v:href><v:propstat><v:status>HTTP/1.1 404 Missing</v:status><v:prop><v:getcontentlength>invalid</v:getcontentlength></v:prop></v:propstat><v:propstat><v:status>HTTP/1.1 200 OK</v:status><v:prop><v:getcontentlength>{}</v:getcontentlength><v:getetag>{}</v:getetag></v:prop></v:propstat></v:response>", bytes.len(), etag(bytes)));
                            }
                        }
                    } else {
                        assert_eq!(h["depth"], "0");
                    }
                    xml.push_str("</v:multistatus>");
                    reply(207, xml)
                }
                "GET" => match self.files.get(path) {
                    Some(bytes) => Response::builder()
                        .header("etag", etag(bytes))
                        .body(bytes.clone())
                        .unwrap(),
                    None => reply(404, ""),
                },
                "PUT" => {
                    assert_eq!(
                        h["content-type"],
                        if path.ends_with(".json") {
                            "application/json"
                        } else {
                            "application/octet-stream"
                        }
                    );
                    if h.contains_key(header::IF_MATCH) || h.contains_key(header::IF_NONE_MATCH) {
                        if let Some((status, message)) = self.reject_condition {
                            return reply(status, message);
                        }
                        if self.honor_conditions {
                            let current = self.files.get(path).map(|b| etag(b));
                            if h.get(header::IF_MATCH)
                                .is_some_and(|v| Some(v.to_str().unwrap()) != current.as_deref())
                                || h.contains_key(header::IF_NONE_MATCH) && current.is_some()
                            {
                                return reply(412, "");
                            }
                        }
                    }
                    self.files.insert(path.to_owned(), req.body().clone());
                    Response::builder()
                        .status(201)
                        .header("etag", etag(req.body()))
                        .body(Bytes::new())
                        .unwrap()
                }
                "DELETE" => reply(
                    if self.files.remove(path).is_some() {
                        204
                    } else {
                        404
                    },
                    "",
                ),
                _ => reply(405, ""),
            }
        }
    }

    async fn exercise(tcp: bool) {
        let state = Arc::new(Mutex::new(Dav {
            honor_conditions: true,
            ..Default::default()
        }));
        let shared = state.clone();
        let server = Server::start(tcp, move |r| {
            std::future::ready(shared.lock().unwrap().respond(r))
        })
        .await;
        let cfg = config(&server.endpoint);
        let backend = build_sync_client(&cfg, &password(), server.http.clone()).unwrap();
        backend.ensure_ready().await.unwrap();
        let wire = "/dav/base%20path/Mica%20Term/%E8%B5%84%E6%96%99/";
        assert_eq!(
            state
                .lock()
                .unwrap()
                .requests
                .iter()
                .map(|(m, p, _)| format!("{m} {p}"))
                .collect::<Vec<_>>(),
            [
                "MKCOL /dav/base%20path/Mica%20Term/".into(),
                format!("MKCOL {wire}"),
                format!("MKCOL {wire}snapshots/"),
                format!("PROPFIND {wire}snapshots/")
            ]
        );
        let key = "snapshots/文 &%.enc";
        let bytes = Bytes::from_static(b"hello");
        let tag = backend
            .put_object(key, bytes.clone(), PutCondition::IfNoneMatchStar)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            backend.get_object(key).await.unwrap(),
            Some((bytes.clone(), Some(tag.clone())))
        );
        assert_eq!(
            backend.list_objects("snapshots/").await.unwrap(),
            [RemoteObjectMeta {
                rel_path: key.into(),
                size: 5,
                etag: Some(tag.clone())
            }]
        );
        assert_eq!(
            backend
                .put_object(key, bytes.clone(), PutCondition::IfNoneMatchStar)
                .await
                .unwrap_err(),
            SyncError::PreconditionFailed
        );
        backend
            .put_object(key, bytes, PutCondition::IfMatch(tag))
            .await
            .unwrap();
        backend.delete_object(key).await.unwrap();
        backend.delete_object(key).await.unwrap();
        assert!(backend.get_object(key).await.unwrap().is_none());
        let wrong = SyncBackendSecret {
            password_or_secret_key: "wrong".into(),
        };
        let branded = SyncConfig {
            provider: SyncProviderKind::JianguoyunWebDav,
            endpoint: "http://dav.jianguoyun.com/dav/".into(),
            ..cfg
        };
        let denied = build_sync_client(&branded, &wrong, server.aliased_client())
            .unwrap()
            .ensure_ready()
            .await
            .unwrap_err();
        assert!(
            matches!(denied, SyncError::AuthFailed(s) if s.contains("401") && s.contains("账户信息 -> 安全选项 -> 第三方应用管理"))
        );
    }

    #[tokio::test]
    async fn webdav_loopback() {
        exercise(true).await;
    }
    #[tokio::test]
    async fn webdav_in_memory_http() {
        exercise(false).await;
    }

    #[tokio::test]
    async fn list_propagates_directory_failures_but_accepts_a_successful_property_group() {
        let denied = "<status>HTTP/1.1 403 Forbidden</status>";
        let denied_prop = format!("<propstat>{denied}</propstat>");
        let ok_prop = "<propstat><status>HTTP/1.1 200 OK</status></propstat>";
        for (response, ok) in [
            (denied.to_owned(), false),
            (format!("<href>./</href>{denied}{ok_prop}"), false),
            (format!("<href>./</href>{denied_prop}{denied_prop}"), false),
            (format!("<href>./</href>{denied_prop}{ok_prop}"), true),
            (format!("<href>denied</href>{denied}"), true),
        ] {
            let xml =
                format!("<multistatus xmlns='DAV:'><response>{response}</response></multistatus>");
            let server =
                Server::start(false, move |_| std::future::ready(reply(207, xml.clone()))).await;
            let backend =
                build_sync_client(&config(&server.endpoint), &password(), server.http.clone())
                    .unwrap();
            let result = backend.list_objects("snapshots/").await;
            if ok {
                assert!(result.unwrap().is_empty());
            } else {
                assert!(matches!(result, Err(SyncError::AuthFailed(s)) if s.contains("403")));
            }
        }
    }

    #[tokio::test]
    async fn invalid_multistatus_and_embedded_auth_failure_are_visible() {
        let server = Server::start(false, |req| async move {
            if req.method().as_str() == "MKCOL" {
                reply(302, "")
            } else if req.headers()["depth"] == "0" {
                reply(207, "<multistatus xmlns='DAV:'><response><status>HTTP/1.1 403 Forbidden</status></response></multistatus>")
            } else {
                reply(207, "<bad")
            }
        }).await;
        let b =
            build_sync_client(&config(&server.endpoint), &password(), server.http.clone()).unwrap();
        assert!(
            matches!(b.ensure_ready().await, Err(SyncError::AuthFailed(s)) if s.contains("403"))
        );
        assert!(
            matches!(b.list_objects("snapshots/").await, Err(SyncError::Storage(s)) if s.contains("XML"))
        );
    }
}
