//! VS Code Color Theme (`.json` / `.jsonc`) & Extension Package (`.vsix` / Marketplace / Open VSX)
//! parser and downloader for Mica Term.
//!
//! Supports:
//! - Visual Studio Marketplace URLs (`https://marketplace.visualstudio.com/items?itemName=publisher.ext`)
//! - Open VSX URLs (`https://open-vsx.org/extension/publisher/ext`)
//! - Extension IDs & CLI snippets (`publisher.ext`, `vscode:extension/publisher.ext`, `ext install publisher.ext`)
//! - Direct `.vsix` or `.json` / `.jsonc` theme URLs (including GitHub blob URLs)
//! - Offline `.vsix` archives (pure-Rust PKZIP + `flate2` reader, including `"include"` chains & `package.nls.json`)
//! - Full VS Code workbench + integrated terminal + `tokenColors` fallback synthesis into `ThemeSpec`.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use flate2::read::{DeflateDecoder, GzDecoder};
use http::{HeaderValue, Method, Request, Uri, header};
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde_json::{Map, Value, json};
use url::Url;

use crate::ui::theme_catalog::{
    ThemeCategory, ThemeSpec, builtin_default_dark, builtin_default_light, contrast_ratio,
    ensure_readable_fg, mix_hex, relative_luminance,
};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_ZIP_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_REDIRECTS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VsCodeThemeSource {
    Extension {
        publisher: String,
        extension: String,
        version: Option<String>,
        prefer_open_vsx: bool,
    },
    DirectUrl(String),
}

#[derive(Debug, Clone)]
pub struct FetchedVsCodeExtension {
    pub source_label: String,
    pub slug_prefix: String,
    pub themes: Vec<ThemeSpec>,
}

/// Parses user-pasted VS Code Marketplace URLs, Open VSX URLs, `vscode:extension/...` URIs,
/// `ext install ...` / `code --install-extension ...` commands, bare `publisher.extension` IDs,
/// or direct `.vsix` / `.json` URLs.
pub fn parse_vscode_theme_source(raw: &str) -> Result<VsCodeThemeSource> {
    let mut s = raw.trim().trim_matches(['"', '\'']).trim();
    if s.is_empty() {
        bail!("请输入 VS Code 插件地址（如 https://marketplace.visualstudio.com/items?itemName=liviuschera.noctis）或插件 ID（如 liviuschera.noctis）");
    }

    for prefix in [
        "ext install ",
        "code --install-extension ",
        "code-insiders --install-extension ",
        "cursor --install-extension ",
        "codium --install-extension ",
    ] {
        if s.len() > prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            s = s[prefix.len()..].trim();
            break;
        }
    }

    if s.len() > "vscode:extension/".len()
        && s[.."vscode:extension/".len()].eq_ignore_ascii_case("vscode:extension/")
    {
        let id_part = s["vscode:extension/".len()..]
            .split(['?', '#', '/'])
            .next()
            .unwrap_or("")
            .trim();
        return parse_extension_id(id_part, false);
    }

    if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("HTTP://") || s.starts_with("HTTPS://") {
        let parsed = Url::parse(s).with_context(|| format!("无效的 URL 地址 `{s}`"))?;
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();

        if host == "marketplace.visualstudio.com" {
            let mut item_name: Option<String> = None;
            let mut version: Option<String> = None;
            for (k, v) in parsed.query_pairs() {
                if k.eq_ignore_ascii_case("itemName") && !v.trim().is_empty() {
                    item_name = Some(v.trim().to_string());
                } else if k.eq_ignore_ascii_case("version") && !v.trim().is_empty() {
                    version = Some(v.trim().to_string());
                }
            }
            if let Some(item) = item_name {
                let mut src = parse_extension_id(&item, false)?;
                if let VsCodeThemeSource::Extension {
                    version: ref mut ver_slot,
                    ..
                } = src
                    && ver_slot.is_none()
                {
                    *ver_slot = version;
                }
                return Ok(src);
            }
            if parsed.path().contains("/vspackage") || parsed.path().ends_with(".vsix") {
                return Ok(VsCodeThemeSource::DirectUrl(parsed.to_string()));
            }
            bail!("该 Visual Studio Marketplace 链接缺少 `itemName=publisher.extension` 参数");
        }

        if host == "open-vsx.org" || host == "www.open-vsx.org" {
            let segs: Vec<&str> = parsed
                .path_segments()
                .map(|it| it.filter(|p| !p.is_empty()).collect())
                .unwrap_or_default();
            if segs.first().copied() == Some("extension") && segs.len() >= 3 {
                validate_ident_segment(segs[1], "publisher")?;
                validate_ident_segment(segs[2], "extension")?;
                let version = segs.get(3).map(|v| (*v).to_string());
                return Ok(VsCodeThemeSource::Extension {
                    publisher: segs[1].to_string(),
                    extension: segs[2].to_string(),
                    version,
                    prefer_open_vsx: true,
                });
            }
            return Ok(VsCodeThemeSource::DirectUrl(parsed.to_string()));
        }

        if host == "github.com" {
            let segs: Vec<&str> = parsed
                .path_segments()
                .map(|it| it.filter(|p| !p.is_empty()).collect())
                .unwrap_or_default();
            if segs.len() >= 5 && segs[2] == "blob" {
                let raw_url = format!(
                    "https://raw.githubusercontent.com/{}/{}/{}",
                    segs[0],
                    segs[1],
                    segs[3..].join("/")
                );
                return Ok(VsCodeThemeSource::DirectUrl(raw_url));
            }
        }

        return Ok(VsCodeThemeSource::DirectUrl(parsed.to_string()));
    }

    parse_extension_id(s, false)
}

fn parse_extension_id(raw: &str, prefer_open_vsx: bool) -> Result<VsCodeThemeSource> {
    let cleaned = raw.trim();
    let (id_part, version) = match cleaned.split_once('@') {
        Some((id, ver)) if !ver.trim().is_empty() => (id.trim(), Some(ver.trim().to_string())),
        _ => (cleaned, None),
    };
    let Some((publisher, extension)) = id_part.split_once('.') else {
        bail!(
            "无法识别 VS Code 插件标识 `{raw}`（格式应为 `publisher.extension` 或完整 Marketplace 链接）"
        );
    };
    if extension.contains('.') {
        bail!("无效的插件标识 `{id_part}`（应为 `publisher.extension` 两段式）");
    }
    validate_ident_segment(publisher, "publisher")?;
    validate_ident_segment(extension, "extension")?;
    Ok(VsCodeThemeSource::Extension {
        publisher: publisher.to_string(),
        extension: extension.to_string(),
        version,
        prefer_open_vsx,
    })
}

fn validate_ident_segment(seg: &str, field: &str) -> Result<()> {
    if seg.is_empty()
        || !seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        bail!("VS Code 插件 `{field}` 字段包含非法字符：`{seg}`");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Async HTTP Downloader for VS Code Marketplace / Open VSX / Direct URLs
// ---------------------------------------------------------------------------

type HttpsTransport = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

fn build_https_client() -> Result<HttpsTransport> {
    let native = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    if roots.add_parsable_certificates(native.certs).0 == 0 {
        bail!("未能加载系统 TLS 根证书：{:?}", native.errors);
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .context("初始化 TLS 协议失败")?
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

async fn http_request_bytes(
    client: &HttpsTransport,
    mut method: Method,
    initial_url: &str,
    extra_headers: &[(&'static str, &'static str)],
    mut body: Bytes,
) -> Result<Vec<u8>> {
    let mut current_url =
        Url::parse(initial_url).with_context(|| format!("无效的请求 URL `{initial_url}`"))?;

    for _hop in 0..=MAX_REDIRECTS {
        if !matches!(current_url.scheme(), "https" | "http") {
            bail!("不支持的协议 `{}`", current_url.scheme());
        }
        let uri: Uri = current_url
            .as_str()
            .parse()
            .with_context(|| format!("无效的 URI `{current_url}`"))?;

        let mut req_builder = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header(header::USER_AGENT, "MicaTerm/0.2")
            .header(header::ACCEPT_ENCODING, "gzip, identity");
        for &(k, v) in extra_headers {
            req_builder = req_builder.header(k, HeaderValue::from_static(v));
        }
        let req = req_builder
            .body(Full::new(body.clone()))
            .context("构造 HTTP 请求失败")?;

        let resp = tokio::time::timeout(HTTP_TIMEOUT, client.request(req))
            .await
            .with_context(|| format!("请求超时 `{current_url}`"))?
            .with_context(|| format!("网络请求失败 `{current_url}`"))?;

        let status = resp.status();
        if status.is_redirection()
            && let Some(loc) = resp.headers().get(header::LOCATION)
            && let Ok(loc_str) = loc.to_str()
        {
            current_url = current_url
                .join(loc_str)
                .with_context(|| format!("解析重定向地址失败 `{loc_str}`"))?;
            if matches!(status.as_u16(), 301..=303) {
                method = Method::GET;
                body = Bytes::new();
            }
            continue;
        }

        if !status.is_success() {
            bail!("远端服务器返回 HTTP {status}（{current_url}）");
        }

        let is_gzip_header = resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|enc| enc.to_ascii_lowercase().contains("gzip"));

        let collected = tokio::time::timeout(
            HTTP_TIMEOUT,
            Limited::new(resp.into_body(), MAX_DOWNLOAD_BYTES).collect(),
        )
        .await
        .with_context(|| format!("下载响应体超时 `{current_url}`"))?
        .map_err(|err| {
            if err.is::<LengthLimitError>() {
                anyhow::anyhow!("主题包体积超过 64 MiB 安全上限")
            } else {
                anyhow::anyhow!("读取响应数据失败：{err}")
            }
        })?
        .to_bytes();

        return maybe_gunzip_bytes(&collected, is_gzip_header);
    }

    bail!("HTTP 重定向次数超过上限 ({MAX_REDIRECTS})")
}

pub fn maybe_gunzip_bytes(raw: &[u8], force_gzip: bool) -> Result<Vec<u8>> {
    let has_gzip_magic = raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b;
    if !force_gzip && !has_gzip_magic {
        return Ok(raw.to_vec());
    }
    let mut decoder = GzDecoder::new(raw).take((MAX_DOWNLOAD_BYTES + 1) as u64);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .context("解压 GZIP 主题数据包失败")?;
    if out.len() > MAX_DOWNLOAD_BYTES {
        bail!("解压后的主题包体积超过 64 MiB 安全上限");
    }
    Ok(out)
}

pub async fn fetch_vscode_themes(raw_input: &str) -> Result<FetchedVsCodeExtension> {
    let source = parse_vscode_theme_source(raw_input)?;
    let client = build_https_client()?;

    match source {
        VsCodeThemeSource::DirectUrl(url_str) => {
            let bytes = http_request_bytes(&client, Method::GET, &url_str, &[], Bytes::new()).await?;
            let parsed_url = Url::parse(&url_str).ok();
            let file_stem = parsed_url
                .as_ref()
                .and_then(|u| u.path_segments())
                .and_then(|mut s| s.next_back())
                .and_then(|s| s.split('.').next())
                .filter(|s| !s.is_empty())
                .unwrap_or("vscode-remote");

            if looks_like_zip(&bytes) || url_str.to_ascii_lowercase().ends_with(".vsix") {
                let (ext_label, themes) = extract_vsix_themes(&bytes, None)?;
                Ok(FetchedVsCodeExtension {
                    slug_prefix: sanitize_slug(&ext_label),
                    source_label: ext_label,
                    themes,
                })
            } else {
                let text = std::str::from_utf8(&bytes)
                    .context("远端主题文件不是有效的 UTF-8 JSON 或 VSIX 压缩包")?;
                let spec = parse_vscode_theme_json_str(
                    &format!("vscode-{}", sanitize_slug(file_stem)),
                    &humanize_stem(file_stem),
                    "VS Code 远端主题",
                    None,
                    text,
                )?;
                Ok(FetchedVsCodeExtension {
                    source_label: spec.name.clone(),
                    slug_prefix: sanitize_slug(&spec.name),
                    themes: vec![spec],
                })
            }
        }
        VsCodeThemeSource::Extension {
            publisher,
            extension,
            version,
            prefer_open_vsx,
        } => {
            let ext_id = format!("{publisher}.{extension}");
            let vsix_bytes = download_extension_vsix(
                &client,
                &publisher,
                &extension,
                version.as_deref(),
                prefer_open_vsx,
            )
            .await?;

            let (_, themes) = extract_vsix_themes(&vsix_bytes, Some(&ext_id))?;
            Ok(FetchedVsCodeExtension {
                source_label: ext_id.clone(),
                slug_prefix: sanitize_slug(&format!("{publisher}-{extension}")),
                themes,
            })
        }
    }
}

async fn download_extension_vsix(
    client: &HttpsTransport,
    publisher: &str,
    extension: &str,
    version: Option<&str>,
    prefer_open_vsx: bool,
) -> Result<Vec<u8>> {
    let mut errors = Vec::new();

    if prefer_open_vsx {
        match fetch_from_open_vsx(client, publisher, extension, version).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) => errors.push(format!("Open VSX: {e:#}")),
        }
    }

    match fetch_from_vs_marketplace(client, publisher, extension, version).await {
        Ok(bytes) => return Ok(bytes),
        Err(e) => errors.push(format!("VS Marketplace: {e:#}")),
    }

    if !prefer_open_vsx {
        match fetch_from_open_vsx(client, publisher, extension, version).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) => errors.push(format!("Open VSX: {e:#}")),
        }
    }

    bail!(
        "无法下载插件 `{publisher}.{extension}` 的 VSIX 包：{}",
        errors.join("；")
    )
}

async fn fetch_from_vs_marketplace(
    client: &HttpsTransport,
    publisher: &str,
    extension: &str,
    version: Option<&str>,
) -> Result<Vec<u8>> {
    let ext_id = format!("{publisher}.{extension}");
    let query_body = json!({
        "filters": [{
            "criteria": [{
                "filterType": 7,
                "value": ext_id,
            }],
            "pageNumber": 1,
            "pageSize": 1,
            "sortBy": 0,
            "sortOrder": 0,
        }],
        "assetTypes": ["Microsoft.VisualStudio.Services.VSIXPackage"],
        "flags": 914,
    });

    let mut candidate_urls = Vec::new();

    if let Ok(resp_bytes) = http_request_bytes(
        client,
        Method::POST,
        "https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery",
        &[
            ("accept", "application/json;api-version=3.0-preview.1"),
            ("content-type", "application/json"),
        ],
        Bytes::from(serde_json::to_vec(&query_body)?),
    )
    .await
        && let Ok(doc) = serde_json::from_slice::<Value>(&resp_bytes)
        && let Some(url) = extract_marketplace_vsix_url(&doc, version)
    {
        candidate_urls.push(url);
    }

    let ver_seg = version.unwrap_or("latest");
    candidate_urls.push(format!(
        "https://{}.gallery.vsassets.io/_apis/public/gallery/publisher/{publisher}/extension/{extension}/{ver_seg}/assetbyname/Microsoft.VisualStudio.Services.VSIXPackage",
        publisher.to_ascii_lowercase()
    ));

    let mut last_err = None;
    for url in candidate_urls {
        match http_request_bytes(client, Method::GET, &url, &[], Bytes::new()).await {
            Ok(bytes) if looks_like_zip(&bytes) => return Ok(bytes),
            Ok(_) => {
                last_err = Some(anyhow::anyhow!("响应内容不是有效的 VSIX 压缩包 ({url})"));
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未找到插件 `{ext_id}`")))
}

fn extract_marketplace_vsix_url(doc: &Value, requested_version: Option<&str>) -> Option<String> {
    let versions = doc
        .get("results")?
        .as_array()?
        .first()?
        .get("extensions")?
        .as_array()?
        .first()?
        .get("versions")?
        .as_array()?;

    let chosen = if let Some(req_ver) = requested_version {
        versions
            .iter()
            .find(|v| v.get("version").and_then(Value::as_str) == Some(req_ver))
    } else {
        versions
            .iter()
            .find(|v| {
                v.get("targetPlatform")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            })
            .or_else(|| versions.first())
    }?;

    if let Some(files) = chosen.get("files").and_then(Value::as_array) {
        for f in files {
            if f.get("assetType").and_then(Value::as_str)
                == Some("Microsoft.VisualStudio.Services.VSIXPackage")
                && let Some(src) = f.get("source").and_then(Value::as_str)
                && !src.is_empty()
            {
                return Some(src.to_string());
            }
        }
    }

    chosen
        .get("assetUri")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .map(|u| {
            format!(
                "{}/Microsoft.VisualStudio.Services.VSIXPackage",
                u.trim_end_matches('/')
            )
        })
}

async fn fetch_from_open_vsx(
    client: &HttpsTransport,
    publisher: &str,
    extension: &str,
    version: Option<&str>,
) -> Result<Vec<u8>> {
    let meta_url = match version {
        Some(ver) => format!("https://open-vsx.org/api/{publisher}/{extension}/{ver}"),
        None => format!("https://open-vsx.org/api/{publisher}/{extension}"),
    };
    let meta_bytes = http_request_bytes(
        client,
        Method::GET,
        &meta_url,
        &[("accept", "application/json")],
        Bytes::new(),
    )
    .await?;
    let meta: Value =
        serde_json::from_slice(&meta_bytes).context("解析 Open VSX 元数据 JSON 失败")?;
    let download_url = meta
        .get("files")
        .and_then(|f| f.get("download"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .with_context(|| format!("Open VSX 未返回 `{publisher}.{extension}` 的 VSIX 下载链接"))?;

    let bytes = http_request_bytes(client, Method::GET, download_url, &[], Bytes::new()).await?;
    if !looks_like_zip(&bytes) {
        bail!("Open VSX 下载内容不是有效的 VSIX 压缩包");
    }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Pure-Rust VSIX (PKZIP) Archive Reader
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ZipEntryMeta {
    method: u16,
    comp_size: usize,
    local_offset: usize,
}

struct ZipArchiveView<'a> {
    data: &'a [u8],
    entries: HashMap<String, ZipEntryMeta>,
    lowercase_map: HashMap<String, String>,
}

pub fn looks_like_zip(bytes: &[u8]) -> bool {
    (bytes.len() >= 4 && &bytes[..4] == b"PK\x03\x04")
        || (bytes.len() >= 22 && find_eocd_offset(bytes).is_some())
}

fn find_eocd_offset(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let min_pos = data.len().saturating_sub(22 + 65535);
    for pos in (min_pos..=data.len() - 22).rev() {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([data[pos + 20], data[pos + 21]]) as usize;
            if pos + 22 + comment_len <= data.len() {
                return Some(pos);
            }
        }
    }
    None
}

impl<'a> ZipArchiveView<'a> {
    fn parse(data: &'a [u8]) -> Result<Self> {
        let eocd_pos = find_eocd_offset(data).context("无效的 VSIX / ZIP 归档（未找到中央目录尾记录）")?;
        let total_entries = u16::from_le_bytes([data[eocd_pos + 10], data[eocd_pos + 11]]) as usize;
        let cd_size = u32::from_le_bytes([
            data[eocd_pos + 12],
            data[eocd_pos + 13],
            data[eocd_pos + 14],
            data[eocd_pos + 15],
        ]) as usize;
        let cd_offset = u32::from_le_bytes([
            data[eocd_pos + 16],
            data[eocd_pos + 17],
            data[eocd_pos + 18],
            data[eocd_pos + 19],
        ]) as usize;

        let cd_end = cd_offset
            .checked_add(cd_size)
            .filter(|&end| end <= data.len())
            .context("VSIX 中央目录偏移超出文件范围")?;

        let mut entries = HashMap::with_capacity(total_entries.min(4096));
        let mut lowercase_map = HashMap::with_capacity(total_entries.min(4096));
        let mut cursor = cd_offset;

        while cursor + 46 <= cd_end {
            if &data[cursor..cursor + 4] != b"PK\x01\x02" {
                break;
            }
            let method = u16::from_le_bytes([data[cursor + 10], data[cursor + 11]]);
            let comp_size = u32::from_le_bytes([
                data[cursor + 20],
                data[cursor + 21],
                data[cursor + 22],
                data[cursor + 23],
            ]) as usize;
            let name_len = u16::from_le_bytes([data[cursor + 28], data[cursor + 29]]) as usize;
            let extra_len = u16::from_le_bytes([data[cursor + 30], data[cursor + 31]]) as usize;
            let comment_len = u16::from_le_bytes([data[cursor + 32], data[cursor + 33]]) as usize;
            let local_offset = u32::from_le_bytes([
                data[cursor + 42],
                data[cursor + 43],
                data[cursor + 44],
                data[cursor + 45],
            ]) as usize;

            let name_start = cursor + 46;
            let next_cursor = name_start
                .checked_add(name_len)
                .and_then(|v| v.checked_add(extra_len))
                .and_then(|v| v.checked_add(comment_len))
                .filter(|&v| v <= cd_end)
                .context("VSIX 中央目录项长度损坏")?;

            if let Ok(raw_name) = std::str::from_utf8(&data[name_start..name_start + name_len]) {
                let norm = normalize_archive_path(raw_name);
                if !norm.is_empty() && !raw_name.ends_with('/') {
                    lowercase_map.insert(norm.to_ascii_lowercase(), norm.clone());
                    entries.insert(
                        norm,
                        ZipEntryMeta {
                            method,
                            comp_size,
                            local_offset,
                        },
                    );
                }
            }
            cursor = next_cursor;
        }

        Ok(Self {
            data,
            entries,
            lowercase_map,
        })
    }

    fn resolve_key(&self, path: &str) -> Option<&str> {
        let norm = normalize_archive_path(path);
        if let Some((k, _)) = self.entries.get_key_value(&norm) {
            return Some(k.as_str());
        }
        self.lowercase_map
            .get(&norm.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn read_utf8(&self, path: &str) -> Result<String> {
        let key = self
            .resolve_key(path)
            .with_context(|| format!("VSIX 包中未找到文件 `{path}`"))?;
        let meta = &self.entries[key];
        let lh = meta.local_offset;
        if lh.checked_add(30).is_none_or(|end| end > self.data.len())
            || &self.data[lh..lh + 4] != b"PK\x03\x04"
        {
            bail!("VSIX 本地文件头损坏 (`{key}`)");
        }
        let l_name_len = u16::from_le_bytes([self.data[lh + 26], self.data[lh + 27]]) as usize;
        let l_extra_len = u16::from_le_bytes([self.data[lh + 28], self.data[lh + 29]]) as usize;
        let data_start = lh
            .checked_add(30)
            .and_then(|v| v.checked_add(l_name_len))
            .and_then(|v| v.checked_add(l_extra_len))
            .context("VSIX 本地文件数据偏移溢出")?;
        let data_end = data_start
            .checked_add(meta.comp_size)
            .filter(|&end| end <= self.data.len())
            .with_context(|| format!("VSIX 条目 `{key}` 数据超出归档边界"))?;
        let payload = &self.data[data_start..data_end];

        let raw_bytes = match meta.method {
            0 => {
                if payload.len() > MAX_ZIP_ENTRY_BYTES {
                    bail!("VSIX 条目 `{key}` 超过 16 MiB 上限");
                }
                payload.to_vec()
            }
            8 => {
                let mut dec =
                    DeflateDecoder::new(payload).take((MAX_ZIP_ENTRY_BYTES + 1) as u64);
                let mut buf = Vec::new();
                dec.read_to_end(&mut buf)
                    .with_context(|| format!("解压 VSIX 条目 `{key}` 失败"))?;
                if buf.len() > MAX_ZIP_ENTRY_BYTES {
                    bail!("VSIX 条目 `{key}` 解压后超过 16 MiB 上限");
                }
                buf
            }
            other => bail!("VSIX 条目 `{key}` 使用了不支持的 ZIP 压缩算法 ({other})"),
        };

        let text = std::str::from_utf8(&raw_bytes)
            .with_context(|| format!("VSIX 条目 `{key}` 不是有效的 UTF-8 文本"))?;
        Ok(text.strip_prefix('\u{feff}').unwrap_or(text).to_string())
    }
}

fn normalize_archive_path(raw: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn join_archive_path(base_dir: &str, rel: &str) -> String {
    if base_dir.is_empty() {
        normalize_archive_path(rel)
    } else {
        normalize_archive_path(&format!("{base_dir}/{rel}"))
    }
}

fn parent_archive_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(idx) => &path[..idx],
        None => "",
    }
}

/// Extracts all contributed VS Code color themes from a `.vsix` package buffer.
/// Returns `(extension_label, Vec<ThemeSpec>)`.
pub fn extract_vsix_themes(
    raw_bytes: &[u8],
    extension_hint: Option<&str>,
) -> Result<(String, Vec<ThemeSpec>)> {
    let unzipped = maybe_gunzip_bytes(raw_bytes, false)?;
    let zip = ZipArchiveView::parse(&unzipped)?;

    let pkg_path = if let Some(k) = zip.resolve_key("extension/package.json") {
        k.to_string()
    } else if let Some(k) = zip.resolve_key("package.json") {
        k.to_string()
    } else {
        let mut fallback = zip
            .entries
            .keys()
            .filter(|k| k.ends_with("/package.json"))
            .cloned()
            .collect::<Vec<_>>();
        fallback.sort_by_key(String::len);
        fallback
            .into_iter()
            .next()
            .context("VSIX 包中未找到 `extension/package.json` 清单")?
    };

    let pkg_dir = parent_archive_dir(&pkg_path).to_string();
    let pkg_raw = zip.read_utf8(&pkg_path)?;
    let pkg_json: Value = parse_jsonc_value(&pkg_raw).context("解析 VSIX `package.json` 失败")?;

    let nls_map: HashMap<String, String> = zip
        .read_utf8(&join_archive_path(&pkg_dir, "package.nls.json"))
        .ok()
        .and_then(|s| parse_jsonc_value(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .map(|obj| {
            obj.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    let localize = |raw_str: &str| -> String {
        if let Some(key) = raw_str.strip_prefix('%').and_then(|s| s.strip_suffix('%'))
            && let Some(val) = nls_map.get(key)
        {
            return val.clone();
        }
        raw_str.to_string()
    };

    let ext_label = extension_hint
        .map(str::to_string)
        .or_else(|| {
            let pub_name = pkg_json.get("publisher").and_then(Value::as_str);
            let name = pkg_json.get("name").and_then(Value::as_str);
            pub_name.zip(name).map(|(p, n)| format!("{p}.{n}"))
        })
        .or_else(|| {
            pkg_json
                .get("displayName")
                .and_then(Value::as_str)
                .map(&localize)
        })
        .unwrap_or_else(|| "vscode-extension".to_string());

    let contributed = pkg_json
        .get("contributes")
        .and_then(|c| c.get("themes"))
        .and_then(Value::as_array)
        .with_context(|| format!("插件 `{ext_label}` 未声明任何 `contributes.themes` 颜色主题"))?;

    if contributed.is_empty() {
        bail!("插件 `{ext_label}` 的 `contributes.themes` 列表为空");
    }

    let subtitle = format!("VS Code · {ext_label}");
    let mut specs = Vec::with_capacity(contributed.len());
    let mut parse_errors = Vec::new();

    for (idx, item) in contributed.iter().enumerate() {
        let Some(rel_path) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        let theme_entry_path = join_archive_path(&pkg_dir, rel_path);
        let label = item
            .get("label")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(&localize)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let stem = theme_entry_path
                    .rsplit('/')
                    .next()
                    .and_then(|f| f.split('.').next())
                    .unwrap_or("Theme");
                humanize_stem(stem)
            });

        let ui_dark_hint = item
            .get("uiTheme")
            .and_then(Value::as_str)
            .map(|u| !matches!(u, "vs" | "hc-light"));

        match load_merged_vscode_theme_in_zip(&zip, &theme_entry_path, 0).and_then(|merged_val| {
            let temp_id = format!(
                "vscode-{}-{}-{idx}",
                sanitize_slug(&ext_label),
                sanitize_slug(&label)
            );
            convert_vscode_theme_value(&temp_id, &label, &subtitle, ui_dark_hint, &merged_val)
        }) {
            Ok(spec) => specs.push(spec),
            Err(err) => parse_errors.push(format!("{label}: {err:#}")),
        }
    }

    if specs.is_empty() {
        bail!(
            "未能从插件 `{ext_label}` 解析出任何可用主题：{}",
            parse_errors.join("；")
        );
    }

    Ok((ext_label, specs))
}

fn load_merged_vscode_theme_in_zip(
    zip: &ZipArchiveView<'_>,
    entry_path: &str,
    depth: usize,
) -> Result<Value> {
    if depth > 6 {
        bail!("VS Code 主题 `include` 继承层级过深");
    }
    let raw = zip.read_utf8(entry_path)?;
    let mut current =
        parse_jsonc_value(&raw).with_context(|| format!("解析主题 JSON `{entry_path}` 失败"))?;

    if let Some(inc_rel) = current
        .get("include")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let parent_path = join_archive_path(parent_archive_dir(entry_path), &inc_rel);
        if let Ok(base) = load_merged_vscode_theme_in_zip(zip, &parent_path, depth + 1) {
            current = merge_vscode_theme_values(base, current);
        }
    }

    Ok(current)
}

fn merge_vscode_theme_values(mut base: Value, child: Value) -> Value {
    let (Some(base_obj), Some(child_obj)) = (base.as_object_mut(), child.as_object()) else {
        return child;
    };
    for (k, v) in child_obj {
        match k.as_str() {
            "colors" => {
                if let Some(child_colors) = v.as_object() {
                    let target = base_obj
                        .entry("colors")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(target_colors) = target.as_object_mut() {
                        for (ck, cv) in child_colors {
                            target_colors.insert(ck.clone(), cv.clone());
                        }
                    }
                }
            }
            "tokenColors" => {
                if let Some(child_tokens) = v.as_array() {
                    let target = base_obj
                        .entry("tokenColors")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(target_arr) = target.as_array_mut() {
                        target_arr.extend(child_tokens.iter().cloned());
                    }
                }
            }
            _ => {
                base_obj.insert(k.clone(), v.clone());
            }
        }
    }
    base
}

// ---------------------------------------------------------------------------
// JSONC Sanitizer & VS Code Color Theme -> ThemeSpec Converter
// ---------------------------------------------------------------------------

/// Strips UTF-8 BOM, `//` line comments, `/* ... */` block comments, and trailing commas
/// outside string literals so VS Code JSONC files parse cleanly with `serde_json`.
pub fn sanitize_jsonc(input: &str) -> String {
    let src = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = src.as_bytes();
    let mut no_comments = String::with_capacity(src.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        if in_string {
            let ch = src[i..].chars().next().unwrap();
            no_comments.push(ch);
            i += ch.len_utf8();
            if ch == '\\' && i < bytes.len() {
                let esc = src[i..].chars().next().unwrap();
                no_comments.push(esc);
                i += esc.len_utf8();
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        if bytes[i] == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }

        let ch = src[i..].chars().next().unwrap();
        no_comments.push(ch);
        i += ch.len_utf8();
    }

    // Second pass: drop trailing commas immediately preceding `}` or `]` (ignoring whitespace).
    let nc_bytes = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    let mut in_str = false;
    while j < nc_bytes.len() {
        if in_str {
            let ch = no_comments[j..].chars().next().unwrap();
            out.push(ch);
            j += ch.len_utf8();
            if ch == '\\' && j < nc_bytes.len() {
                let esc = no_comments[j..].chars().next().unwrap();
                out.push(esc);
                j += esc.len_utf8();
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }

        if nc_bytes[j] == b'"' {
            in_str = true;
            out.push('"');
            j += 1;
            continue;
        }

        if nc_bytes[j] == b',' {
            let mut k = j + 1;
            while k < nc_bytes.len() && nc_bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < nc_bytes.len() && matches!(nc_bytes[k], b'}' | b']') {
                j += 1;
                continue;
            }
        }

        let ch = no_comments[j..].chars().next().unwrap();
        out.push(ch);
        j += ch.len_utf8();
    }

    out
}

pub fn parse_jsonc_value(raw: &str) -> Result<Value> {
    let clean = sanitize_jsonc(raw);
    serde_json::from_str::<Value>(&clean).context("JSON / JSONC 语法解析失败")
}

pub fn parse_vscode_theme_json_str(
    id: &str,
    fallback_name: &str,
    default_subtitle: &str,
    ui_dark_hint: Option<bool>,
    raw: &str,
) -> Result<ThemeSpec> {
    let doc = parse_jsonc_value(raw)?;
    let name = doc
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name);
    convert_vscode_theme_value(id, name, default_subtitle, ui_dark_hint, &doc)
}

/// Parses `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` into `(rgb24, alpha_0_to_1)`.
pub fn parse_css_hex_rgba(raw: &str) -> Option<(u32, f32)> {
    let s = raw
        .trim()
        .trim_matches(['"', '\'', ','])
        .trim_start_matches("0x")
        .trim_start_matches('#');
    if !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match s.len() {
        3 => {
            let r = u32::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u32::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u32::from_str_radix(&s[2..3], 16).ok()? * 17;
            Some(((r << 16) | (g << 8) | b, 1.0))
        }
        4 => {
            let r = u32::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u32::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u32::from_str_radix(&s[2..3], 16).ok()? * 17;
            let a = u32::from_str_radix(&s[3..4], 16).ok()? * 17;
            Some(((r << 16) | (g << 8) | b, a as f32 / 255.0))
        }
        6 => {
            let rgb = u32::from_str_radix(s, 16).ok()?;
            Some((rgb, 1.0))
        }
        8 => {
            let rgb = u32::from_str_radix(&s[0..6], 16).ok()?;
            let a = u32::from_str_radix(&s[6..8], 16).ok()?;
            Some((rgb, a as f32 / 255.0))
        }
        _ => None,
    }
}

pub fn convert_vscode_theme_value(
    id: &str,
    name: &str,
    subtitle: &str,
    ui_dark_hint: Option<bool>,
    doc: &Value,
) -> Result<ThemeSpec> {
    let colors = doc.get("colors").and_then(Value::as_object);
    let token_colors = doc.get("tokenColors").and_then(Value::as_array);
    if colors.is_none() && token_colors.is_none() {
        bail!("未找到 VS Code 主题的 `colors` 或 `tokenColors` 字段");
    }

    let raw_color = |keys: &[&str]| -> Option<(u32, f32)> {
        let map = colors?;
        for &k in keys {
            if let Some(s) = map.get(k).and_then(Value::as_str)
                && let Some(parsed) = parse_css_hex_rgba(s)
            {
                return Some(parsed);
            }
        }
        None
    };

    let explicit_type_dark = doc.get("type").and_then(Value::as_str).and_then(|t| {
        if t.eq_ignore_ascii_case("dark") || t.eq_ignore_ascii_case("hcDark") || t.eq_ignore_ascii_case("hc-black") {
            Some(true)
        } else if t.eq_ignore_ascii_case("light") || t.eq_ignore_ascii_case("hcLight") || t.eq_ignore_ascii_case("hc-light") {
            Some(false)
        } else {
            None
        }
    });

    let bg_seed = raw_color(&["terminal.background", "editor.background", "panel.background"])
        .map(|(rgb, _)| rgb);

    let dark = explicit_type_dark
        .or(ui_dark_hint)
        .or_else(|| bg_seed.map(|bg| relative_luminance(bg) < 0.42))
        .unwrap_or(true);

    let fallback = if dark {
        builtin_default_dark()
    } else {
        builtin_default_light()
    };

    let term_bg = bg_seed.unwrap_or(fallback.term_bg);

    let composite = |keys: &[&str]| -> Option<u32> {
        let (rgb, alpha) = raw_color(keys)?;
        if alpha <= 0.02 {
            return None;
        }
        if alpha >= 0.98 {
            Some(rgb)
        } else {
            Some(mix_hex(term_bg, rgb, alpha))
        }
    };

    let token_hints = extract_token_color_hints(token_colors);

    let term_fg = composite(&["terminal.foreground", "editor.foreground", "foreground"])
        .or(token_hints.foreground)
        .unwrap_or_else(|| ensure_readable_fg(fallback.term_fg, term_bg, dark, 4.5));

    let ansi_keys: [(&str, &str); 8] = [
        ("terminal.ansiBlack", "terminal.ansiBrightBlack"),
        ("terminal.ansiRed", "terminal.ansiBrightRed"),
        ("terminal.ansiGreen", "terminal.ansiBrightGreen"),
        ("terminal.ansiYellow", "terminal.ansiBrightYellow"),
        ("terminal.ansiBlue", "terminal.ansiBrightBlue"),
        ("terminal.ansiMagenta", "terminal.ansiBrightMagenta"),
        ("terminal.ansiCyan", "terminal.ansiBrightCyan"),
        ("terminal.ansiWhite", "terminal.ansiBrightWhite"),
    ];

    let token_fallbacks: [Option<u32>; 8] = [
        None,
        token_hints.red,
        token_hints.green,
        token_hints.yellow,
        token_hints.blue,
        token_hints.magenta,
        token_hints.cyan,
        None,
    ];

    let mut ansi = fallback.ansi;
    for i in 0..8 {
        let (norm_k, bright_k) = ansi_keys[i];
        let norm_v = composite(&[norm_k]);
        let bright_v = composite(&[bright_k]);

        match (norm_v, bright_v, token_fallbacks[i]) {
            (Some(n), Some(b), _) => {
                ansi[i] = n;
                ansi[i + 8] = b;
            }
            (Some(n), None, _) => {
                ansi[i] = n;
                ansi[i + 8] = if i == 0 {
                    mix_hex(n, term_fg, 0.38)
                } else if dark {
                    mix_hex(n, 0xFFFFFF, 0.16)
                } else {
                    mix_hex(n, 0x000000, 0.12)
                };
            }
            (None, Some(b), _) => {
                ansi[i] = b;
                ansi[i + 8] = b;
            }
            (None, None, Some(tok)) => {
                ansi[i] = tok;
                ansi[i + 8] = if dark {
                    mix_hex(tok, 0xFFFFFF, 0.15)
                } else {
                    mix_hex(tok, 0x000000, 0.10)
                };
            }
            (None, None, None) => {
                if i == 0 {
                    ansi[0] = if dark {
                        mix_hex(term_bg, 0xFFFFFF, 0.06)
                    } else {
                        term_fg
                    };
                    ansi[8] = token_hints
                        .comment
                        .unwrap_or_else(|| mix_hex(term_bg, term_fg, 0.45));
                } else if i == 7 {
                    ansi[7] = if dark {
                        term_fg
                    } else {
                        mix_hex(term_fg, term_bg, 0.35)
                    };
                    ansi[15] = if dark { 0xFFFFFF } else { term_fg };
                }
            }
        }
    }

    let raw_accent = composite(&[
        "button.background",
        "activityBarBadge.background",
        "focusBorder",
        "progressBar.background",
        "textLink.foreground",
        "statusBar.background",
    ])
    .unwrap_or(ansi[4]);
    let accent = ensure_readable_fg(raw_accent, term_bg, dark, if dark { 3.2 } else { 2.8 });

    // Handle both standard VS Code cursor semantics (`terminalCursor.foreground` = block color)
    // and themes that accidentally swap `terminalCursor.foreground` and `terminalCursor.background`.
    let cur_fg = composite(&["terminalCursor.foreground", "editorCursor.foreground"]);
    let cur_bg = composite(&["terminalCursor.background", "editorCursor.background"]);
    let (cursor, cursor_text) = match (cur_fg, cur_bg) {
        (Some(fg_c), Some(bg_c)) => {
            if contrast_ratio(fg_c, term_bg) < 1.35 && contrast_ratio(bg_c, term_bg) >= 2.0 {
                (bg_c, Some(fg_c))
            } else {
                (fg_c, Some(bg_c))
            }
        }
        (Some(fg_c), None) => {
            if contrast_ratio(fg_c, term_bg) < 1.35 {
                (accent, None)
            } else {
                (fg_c, None)
            }
        }
        (None, Some(bg_c)) if contrast_ratio(bg_c, term_bg) >= 2.0 => (bg_c, None),
        _ => (accent, None),
    };

    let selection = raw_color(&[
        "terminal.selectionBackground",
        "editor.selectionBackground",
    ])
    .and_then(|(rgb, alpha)| {
        if alpha <= 0.02 {
            None
        } else if (rgb == 0xFFFFFF || rgb == 0x000000) && alpha < 0.45 {
            // Pure white/black low-alpha overlay in VS Code looks better tinted by accent
            Some(accent)
        } else {
            Some(rgb)
        }
    })
    .unwrap_or(accent);

    let ui_bg = composite(&["editor.background"]).unwrap_or(term_bg);
    let sidebar_bg = composite(&["sideBar.background"]).unwrap_or_else(|| {
        if dark {
            mix_hex(ui_bg, 0xFFFFFF, 0.055)
        } else {
            mix_hex(ui_bg, 0x000000, 0.045)
        }
    });
    let titlebar_bg = composite(&[
        "titleBar.activeBackground",
        "editorGroupHeader.tabsBackground",
    ])
    .unwrap_or(sidebar_bg);
    let surface_bg = composite(&[
        "editorWidget.background",
        "dropdown.background",
        "quickInput.background",
    ])
    .unwrap_or_else(|| {
        if dark {
            ui_bg
        } else {
            mix_hex(ui_bg, 0xFFFFFF, 0.65)
        }
    });
    let muted_fg = composite(&[
        "descriptionForeground",
        "tab.inactiveForeground",
        "editorLineNumber.foreground",
    ])
    .or(token_hints.comment)
    .unwrap_or_else(|| mix_hex(term_fg, ui_bg, if dark { 0.44 } else { 0.42 }));

    Ok(ThemeSpec {
        id: id.to_string(),
        name: name.to_string(),
        subtitle: subtitle.to_string(),
        badge: "VS Code".to_string(),
        category: ThemeCategory::Custom,
        dark,
        term_bg,
        term_fg,
        ui_bg,
        sidebar_bg,
        titlebar_bg,
        surface_bg,
        muted_fg,
        accent,
        cursor,
        cursor_text,
        selection,
        ansi,
    })
}

#[derive(Default)]
struct TokenColorHints {
    foreground: Option<u32>,
    comment: Option<u32>,
    red: Option<u32>,
    green: Option<u32>,
    yellow: Option<u32>,
    blue: Option<u32>,
    magenta: Option<u32>,
    cyan: Option<u32>,
}

fn extract_token_color_hints(token_colors: Option<&Vec<Value>>) -> TokenColorHints {
    let mut hints = TokenColorHints::default();
    let Some(rules) = token_colors else {
        return hints;
    };

    for rule in rules {
        let Some(fg_str) = rule
            .get("settings")
            .and_then(|s| s.get("foreground"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some((rgb, alpha)) = parse_css_hex_rgba(fg_str) else {
            continue;
        };
        if alpha < 0.25 {
            continue;
        }

        let scopes: Vec<&str> = match rule.get("scope") {
            Some(Value::String(s)) => s.split(',').map(str::trim).collect(),
            Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).map(str::trim).collect(),
            None => {
                if hints.foreground.is_none() {
                    hints.foreground = Some(rgb);
                }
                continue;
            }
            _ => continue,
        };

        for sc in scopes {
            let s = sc.to_ascii_lowercase();
            if hints.comment.is_none() && (s == "comment" || s.starts_with("comment.")) {
                hints.comment = Some(rgb);
            }
            if hints.green.is_none() && (s == "string" || s == "string.quoted" || s == "markup.inserted") {
                hints.green = Some(rgb);
            }
            if hints.magenta.is_none() && (s == "keyword" || s == "keyword.control" || s == "storage.type") {
                hints.magenta = Some(rgb);
            }
            if hints.blue.is_none()
                && (s == "entity.name.function" || s == "support.function" || s == "variable.function")
            {
                hints.blue = Some(rgb);
            }
            if hints.yellow.is_none()
                && (s == "entity.name.type"
                    || s == "entity.name.class"
                    || s == "support.class"
                    || s == "constant.numeric")
            {
                hints.yellow = Some(rgb);
            }
            if hints.cyan.is_none()
                && (s == "string.regexp" || s == "support.type" || s == "keyword.operator")
            {
                hints.cyan = Some(rgb);
            }
            if hints.red.is_none()
                && (s == "invalid" || s == "entity.name.tag" || s == "markup.deleted")
            {
                hints.red = Some(rgb);
            }
        }
    }

    hints
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if ch.is_alphanumeric() {
            // Preserve CJK / Unicode letters in custom theme filenames cleanly
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "custom-theme".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn humanize_stem(stem: &str) -> String {
    let replaced = stem.replace(['_', '-'], " ");
    let trimmed = replaced.trim();
    if trimmed.is_empty() {
        "VS Code Theme".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::io::Write as _;

    fn build_test_zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for &(name, content, deflate) in files {
            let local_offset = out.len() as u32;
            let (method, payload): (u16, Vec<u8>) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(content).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, content.to_vec())
            };

            let name_bytes = name.as_bytes();
            let comp_len = payload.len() as u32;
            let uncomp_len = content.len() as u32;

            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 ignored by reader
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&uncomp_len.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&comp_len.to_le_bytes());
            cd.extend_from_slice(&uncomp_len.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = files.len() as u16;
        out.extend_from_slice(&cd);

        // End of central directory
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn parses_marketplace_openvsx_cli_and_shorthand_sources() {
        assert_eq!(
            parse_vscode_theme_source(
                "https://marketplace.visualstudio.com/items?itemName=liviuschera.noctis"
            )
            .unwrap(),
            VsCodeThemeSource::Extension {
                publisher: "liviuschera".into(),
                extension: "noctis".into(),
                version: None,
                prefer_open_vsx: false,
            }
        );

        assert_eq!(
            parse_vscode_theme_source("ext install liviuschera.noctis").unwrap(),
            VsCodeThemeSource::Extension {
                publisher: "liviuschera".into(),
                extension: "noctis".into(),
                version: None,
                prefer_open_vsx: false,
            }
        );

        assert_eq!(
            parse_vscode_theme_source("vscode:extension/Catppuccin.catppuccin-vsc").unwrap(),
            VsCodeThemeSource::Extension {
                publisher: "Catppuccin".into(),
                extension: "catppuccin-vsc".into(),
                version: None,
                prefer_open_vsx: false,
            }
        );

        assert_eq!(
            parse_vscode_theme_source("https://open-vsx.org/extension/liviuschera/noctis/10.43.2")
                .unwrap(),
            VsCodeThemeSource::Extension {
                publisher: "liviuschera".into(),
                extension: "noctis".into(),
                version: Some("10.43.2".into()),
                prefer_open_vsx: true,
            }
        );

        assert_eq!(
            parse_vscode_theme_source(
                "https://github.com/liviuschera/noctis/blob/master/themes/noctis.json"
            )
            .unwrap(),
            VsCodeThemeSource::DirectUrl(
                "https://raw.githubusercontent.com/liviuschera/noctis/master/themes/noctis.json"
                    .into()
            )
        );
    }

    #[test]
    fn extracts_noctis_style_vsix_with_jsonc_includes_and_nls() {
        let pkg_json = br##"{
            "publisher": "liviuschera",
            "name": "noctis",
            "contributes": {
                "themes": [
                    {
                        "label": "%theme.noctis%",
                        "uiTheme": "vs-dark",
                        "path": "./themes/noctis.json"
                    },
                    {
                        "label": "Noctis Lux",
                        "uiTheme": "vs",
                        "path": "./themes/lux.json"
                    }
                ]
            }
        }"##;
        let nls_json = br##"{ "theme.noctis": "Noctis" }"##;
        let base_dark = br##"{
            // Base workbench colors with JSONC comments & trailing comma
            "colors": {
                "sideBar.background": "#17232b",
                "terminal.ansiRed": "#ff5370",
                "terminal.ansiGreen": "#addb67",
            },
        }"##;
        let noctis_json = br##"{
            "include": "./base-dark.json",
            /* Noctis main dark variant */
            "colors": {
                "editor.background": "#1b2932",
                "terminal.background": "#1b2932",
                "terminal.foreground": "#d0d0d0",
                "terminalCursor.background": "#ffc44d",
                "terminalCursor.foreground": "#1b2932", // Swapped cursor colors in Noctis!
                "terminal.selectionBackground": "#2e4c5f",
                "terminal.ansiBlue": "#82aaff",
                "terminal.ansiCyan": "#21c7a8",
            },
        }"##;
        let lux_json = br##"{
            "type": "light",
            "colors": {
                "editor.background": "#fef8ec",
                "editor.foreground": "#005661",
            },
            "tokenColors": [
                { "scope": "string", "settings": { "foreground": "#16b673" } },
                { "scope": "keyword", "settings": { "foreground": "#ff5792" } },
            ],
        }"##;

        let vsix = build_test_zip(&[
            ("extension/package.json", pkg_json, true),
            ("extension/package.nls.json", nls_json, false),
            ("extension/themes/base-dark.json", base_dark, true),
            ("extension/themes/noctis.json", noctis_json, true),
            ("extension/themes/lux.json", lux_json, true),
        ]);

        let (ext_label, themes) = extract_vsix_themes(&vsix, None).unwrap();
        assert_eq!(ext_label, "liviuschera.noctis");
        assert_eq!(themes.len(), 2);

        let dark = &themes[0];
        assert_eq!(dark.name, "Noctis");
        assert!(dark.dark);
        assert_eq!(dark.term_bg, 0x1B2932);
        assert_eq!(dark.sidebar_bg, 0x17232B); // Inherited via "include"
        assert_eq!(dark.ansi[1], 0xFF5370); // Inherited via "include"
        assert_eq!(dark.ansi[4], 0x82AAFF);
        assert_eq!(dark.cursor, 0xFFC44D); // Swapped cursor detected automatically!
        assert_eq!(dark.cursor_text, Some(0x1B2932));

        let light = &themes[1];
        assert_eq!(light.name, "Noctis Lux");
        assert!(!light.dark);
        assert_eq!(light.term_bg, 0xFEF8EC);
        assert_eq!(light.ansi[2], 0x16B673); // Synthesized from tokenColors string scope!
        assert_eq!(light.ansi[5], 0xFF5792); // Synthesized from tokenColors keyword scope!
    }

    #[test]
    fn fetches_direct_url_following_redirect_and_gunzipping_vsix() {
        use flate2::write::GzEncoder;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let pkg_json = br##"{
            "publisher": "liviuschera",
            "name": "noctis",
            "contributes": {
                "themes": [
                    { "label": "Noctis Viola", "uiTheme": "vs-dark", "path": "./themes/viola.json" }
                ]
            }
        }"##;
        let viola_json = br##"{
            "colors": {
                "editor.background": "#30243d",
                "terminal.foreground": "#dfd8e8",
                "terminal.ansiMagenta": "#c792ea"
            }
        }"##;
        let vsix = build_test_zip(&[
            ("extension/package.json", pkg_json, true),
            ("extension/themes/viola.json", viola_json, true),
        ]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&vsix).unwrap();
        let gz_vsix = gz.finish().unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                // First request: 302 redirect to /cdn/noctis.vsix
                let (mut sock1, _) = listener.accept().await.unwrap();
                let mut req1 = [0u8; 1024];
                let _ = sock1.read(&mut req1).await.unwrap();
                let resp1 = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/cdn/noctis.vsix\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                sock1.write_all(resp1.as_bytes()).await.unwrap();

                // Second request: gzip-wrapped VSIX payload (Marketplace vspackage behavior)
                let (mut sock2, _) = listener.accept().await.unwrap();
                let mut req2 = [0u8; 1024];
                let _ = sock2.read(&mut req2).await.unwrap();
                let header2 = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    gz_vsix.len()
                );
                sock2.write_all(header2.as_bytes()).await.unwrap();
                sock2.write_all(&gz_vsix).await.unwrap();
            });

            let url = format!("http://{addr}/download/vspackage");
            let fetched = fetch_vscode_themes(&url).await.unwrap();
            assert_eq!(fetched.source_label, "liviuschera.noctis");
            assert_eq!(fetched.themes.len(), 1);
            assert_eq!(fetched.themes[0].name, "Noctis Viola");
            assert_eq!(fetched.themes[0].term_bg, 0x30243D);
            assert_eq!(fetched.themes[0].ansi[5], 0xC792EA);
            server.await.unwrap();
        });
    }
}
