use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tracing::warn;

use crate::{config::MediaSettings, error::AppError};

const MEDIA_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_CAPTION_CHARS: usize = 1024;
/// Decoded document size accepted by `send_document` / `POST /message/document`.
pub const DOCUMENT_MAX_BYTES: usize = 20 * 1024 * 1024;
/// HTTP JSON and MCP request bodies that carry a 20 MiB document as base64.
/// 20 MiB * 4/3 ≈ 26.7 MiB, plus the JSON wrapper and an optional data-URL prefix.
pub const DOCUMENT_MAX_BODY_BYTES: usize = 30 * 1024 * 1024;
const MAX_FILENAME_CHARS: usize = 255;
const MAX_MIMETYPE_CHARS: usize = 127;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Image,
    Document,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentSource {
    Base64(String),
    Url(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedDocument {
    pub bytes: Vec<u8>,
    pub mimetype: String,
    pub filename: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedMedia {
    pub bytes: Vec<u8>,
    /// Normalized content type used for the WhatsApp upload (e.g. `image/jpeg`).
    pub content_type: String,
}

pub fn validate_caption(caption: Option<String>) -> Result<Option<String>, AppError> {
    let Some(caption) = caption.map(|value| value.trim().to_owned()) else {
        return Ok(None);
    };
    if caption.is_empty() {
        return Ok(None);
    }
    if caption.chars().count() > MAX_CAPTION_CHARS {
        return Err(AppError::InvalidRequest("Caption is too long"));
    }
    Ok(Some(caption))
}

pub fn host_allowed(url: &reqwest::Url, media: &MediaSettings) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            media
                .allowed_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(host))
        })
}

pub fn validate_media_url(value: &str, media: &MediaSettings) -> Result<reqwest::Url, AppError> {
    if media.allowed_hosts.is_empty() {
        return Err(AppError::InvalidRequest("Media sending is not configured"));
    }
    let url = reqwest::Url::parse(value.trim())
        .map_err(|_| AppError::InvalidRequest("Invalid media URL"))?;
    if !host_allowed(&url, media) {
        return Err(AppError::InvalidRequest("Media URL host is not allowed"));
    }
    Ok(url)
}

/// Returns a log-safe URL: host + path only. Query strings (tokens) are dropped.
pub fn redact_url_for_log(url: &reqwest::Url) -> String {
    let mut redacted = url.clone();
    redacted.set_query(None);
    redacted.set_fragment(None);
    redacted.to_string()
}

pub async fn download_media(
    http: &reqwest::Client,
    url: reqwest::Url,
    media: &MediaSettings,
    kind: MediaKind,
) -> Result<DownloadedMedia, AppError> {
    let mut response = http
        .get(url)
        .timeout(MEDIA_DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            // reqwest's Display may embed the request URL; never put `url=` in
            // structured fields, and strip any embedded absolute URLs.
            warn!(error = %redact_urls_in_text(&error.to_string()), "media download failed");
            AppError::MediaDownloadFailed
        })?;
    // A redirect may leave the allowed hosts: check where we ended up before
    // reading anything. Log only the redacted final URL (no query tokens).
    if !host_allowed(response.url(), media) {
        warn!(
            url = %redact_url_for_log(response.url()),
            "media download redirected off the allowlist"
        );
        return Err(AppError::InvalidRequest("Media URL host is not allowed"));
    }
    if !response.status().is_success() {
        warn!(status = %response.status(), "media download returned an error");
        return Err(AppError::MediaDownloadFailed);
    }
    let header_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let content_type = match accepted_content_type(kind, &header_type) {
        Some(value) => value,
        None => {
            return Err(AppError::InvalidRequest(match kind {
                MediaKind::Video => "URL is not an MP4 video",
                MediaKind::Image => "URL is not a supported image",
                MediaKind::Document => "URL is not a supported document",
            }));
        }
    };
    let max_bytes = max_bytes_for(kind, media);
    if response
        .content_length()
        .is_some_and(|length| length as usize > max_bytes)
    {
        return Err(AppError::InvalidRequest(too_large_message(kind)));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        warn!(error = %redact_urls_in_text(&error.to_string()), "media download interrupted");
        AppError::MediaDownloadFailed
    })? {
        if bytes.len() + chunk.len() > max_bytes {
            return Err(AppError::InvalidRequest(too_large_message(kind)));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(AppError::MediaDownloadFailed);
    }
    Ok(DownloadedMedia {
        bytes,
        content_type,
    })
}

fn max_bytes_for(kind: MediaKind, media: &MediaSettings) -> usize {
    match kind {
        MediaKind::Video | MediaKind::Image => media.max_bytes,
        MediaKind::Document => DOCUMENT_MAX_BYTES,
    }
}

fn too_large_message(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Video => "Video is too large",
        MediaKind::Image => "Image is too large",
        MediaKind::Document => "Document is too large",
    }
}

fn accepted_content_type(kind: MediaKind, header: &str) -> Option<String> {
    match kind {
        MediaKind::Video => {
            if header.starts_with("video/mp4") || header.starts_with("application/octet-stream") {
                Some("video/mp4".to_owned())
            } else {
                None
            }
        }
        MediaKind::Image => {
            if header.starts_with("image/jpeg") || header.starts_with("image/jpg") {
                Some("image/jpeg".to_owned())
            } else if header.starts_with("image/png") {
                Some("image/png".to_owned())
            } else if header.starts_with("image/webp") {
                Some("image/webp".to_owned())
            } else if header.starts_with("application/octet-stream") {
                Some("image/jpeg".to_owned())
            } else {
                None
            }
        }
        MediaKind::Document => {
            if header.starts_with("text/html") {
                None
            } else {
                Some(
                    normalize_mimetype(header)
                        .unwrap_or_else(|| "application/octet-stream".to_owned()),
                )
            }
        }
    }
}

/// Exactly one of `data_base64` or `url` must be present.
pub fn document_source(
    data_base64: Option<&str>,
    url: Option<&str>,
) -> Result<DocumentSource, AppError> {
    let data_base64 = data_base64.map(str::trim).filter(|value| !value.is_empty());
    let url = url.map(str::trim).filter(|value| !value.is_empty());
    match (data_base64, url) {
        (Some(_), Some(_)) => Err(AppError::InvalidRequest(
            "Provide either data_base64 or url, not both",
        )),
        (None, None) => Err(AppError::InvalidRequest("Provide data_base64 or url")),
        (Some(data), None) => Ok(DocumentSource::Base64(data.to_owned())),
        (None, Some(url)) => Ok(DocumentSource::Url(url.to_owned())),
    }
}

pub fn decode_document_base64(
    value: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<String>), AppError> {
    let value = value.trim();
    let (payload, data_url_mime) = split_data_url(value)?;
    let compact: String = payload
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if compact.is_empty() {
        return Err(AppError::InvalidRequest("Invalid document base64"));
    }
    let bytes = STANDARD
        .decode(compact.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(compact.as_bytes()))
        .map_err(|_| AppError::InvalidRequest("Invalid document base64"))?;
    if bytes.is_empty() {
        return Err(AppError::InvalidRequest("Document is empty"));
    }
    if bytes.len() > max_bytes {
        return Err(AppError::InvalidRequest("Document is too large"));
    }
    Ok((bytes, data_url_mime))
}

fn split_data_url(value: &str) -> Result<(&str, Option<String>), AppError> {
    let Some(rest) = value
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case("data:"))
        .map(|_| &value[5..])
    else {
        return Ok((value, None));
    };
    let Some(comma) = rest.find(',') else {
        return Err(AppError::InvalidRequest("Invalid document base64"));
    };
    let meta = &rest[..comma];
    let payload = &rest[comma + 1..];
    let mut parts = meta.split(';');
    let mime = parts.next().unwrap_or("").trim();
    let is_base64 = parts.any(|part| part.trim().eq_ignore_ascii_case("base64"));
    if !is_base64 {
        return Err(AppError::InvalidRequest("Invalid document base64"));
    }
    let mime = if mime.is_empty() {
        None
    } else {
        normalize_mimetype(mime)
    };
    Ok((payload, mime))
}

pub fn prepare_document(
    bytes: Vec<u8>,
    explicit_mimetype: Option<&str>,
    explicit_filename: Option<&str>,
    hinted_mimetype: Option<&str>,
    hinted_filename: Option<&str>,
    max_bytes: usize,
) -> Result<PreparedDocument, AppError> {
    if bytes.is_empty() {
        return Err(AppError::InvalidRequest("Document is empty"));
    }
    if bytes.len() > max_bytes {
        return Err(AppError::InvalidRequest("Document is too large"));
    }
    let filename_hint = explicit_filename
        .and_then(sanitize_filename)
        .or_else(|| hinted_filename.and_then(sanitize_filename));
    let mimetype = infer_mimetype(
        explicit_mimetype,
        &bytes,
        filename_hint.as_deref().or(hinted_filename),
        hinted_mimetype,
    );
    let filename = filename_hint.unwrap_or_else(|| default_filename(&mimetype));
    Ok(PreparedDocument {
        bytes,
        mimetype,
        filename,
    })
}

pub fn filename_from_url(url: &reqwest::Url) -> Option<String> {
    url.path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .and_then(sanitize_filename)
}

pub fn infer_mimetype(
    explicit: Option<&str>,
    bytes: &[u8],
    filename: Option<&str>,
    hinted: Option<&str>,
) -> String {
    if let Some(mimetype) = explicit.and_then(normalize_mimetype) {
        return mimetype;
    }
    if let Some(mimetype) = mimetype_from_magic(bytes) {
        return mimetype.to_owned();
    }
    if let Some(mimetype) = filename.and_then(mimetype_from_filename) {
        return mimetype.to_owned();
    }
    if let Some(mimetype) = hinted.and_then(normalize_mimetype)
        && mimetype != "application/octet-stream"
    {
        return mimetype;
    }
    "application/octet-stream".to_owned()
}

pub fn sanitize_filename(value: &str) -> Option<String> {
    let name = value
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(value)
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>();
    let name = name.trim().trim_matches('.').trim();
    if name.is_empty() {
        return None;
    }
    let clipped: String = name.chars().take(MAX_FILENAME_CHARS).collect();
    if clipped.is_empty() {
        None
    } else {
        Some(clipped)
    }
}

fn default_filename(mimetype: &str) -> String {
    match mimetype {
        "application/pdf" => "documento.pdf".to_owned(),
        "application/msword" => "documento.doc".to_owned(),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            "documento.docx".to_owned()
        }
        "application/vnd.ms-excel" => "documento.xls".to_owned(),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => {
            "documento.xlsx".to_owned()
        }
        "application/vnd.ms-powerpoint" => "documento.ppt".to_owned(),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            "documento.pptx".to_owned()
        }
        "text/plain" => "documento.txt".to_owned(),
        "text/csv" => "documento.csv".to_owned(),
        "application/zip" => "documento.zip".to_owned(),
        "image/jpeg" => "documento.jpg".to_owned(),
        "image/png" => "documento.png".to_owned(),
        "image/webp" => "documento.webp".to_owned(),
        _ => "documento".to_owned(),
    }
}

fn normalize_mimetype(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_MIMETYPE_CHARS {
        return None;
    }
    let mime = value.split(';').next().unwrap_or(value).trim();
    let (kind, subtype) = mime.split_once('/')?;
    if kind.is_empty()
        || subtype.is_empty()
        || !kind.chars().all(is_mime_token)
        || !subtype.chars().all(is_mime_token)
    {
        return None;
    }
    Some(format!(
        "{}/{}",
        kind.to_ascii_lowercase(),
        subtype.to_ascii_lowercase()
    ))
}

fn is_mime_token(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '!' | '#' | '$' | '&' | '^' | '_' | '.' | '+' | '-'
        )
}

fn mimetype_from_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"%PDF-") {
        Some("application/pdf")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn mimetype_from_filename(filename: &str) -> Option<&'static str> {
    let extension = filename.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "rtf" => "application/rtf",
        "odt" => "application/vnd.oasis.opendocument.text",
        "zip" => "application/zip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "json" => "application/json",
        "xml" => "application/xml",
        _ => return None,
    })
}

/// Strip absolute URLs from free-form text so temporary image-proxy tokens do
/// not land in logs.
pub fn redact_urls_in_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("https://").or_else(|| rest.find("http://")) {
        out.push_str(&rest[..start]);
        out.push_str("[redacted-url]");
        let after_scheme = &rest[start..];
        let end = after_scheme
            .find(|c: char| c.is_whitespace() || c == ')' || c == '"' || c == '\'')
            .unwrap_or(after_scheme.len());
        rest = &after_scheme[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    use super::{
        DOCUMENT_MAX_BYTES, DocumentSource, MediaKind, accepted_content_type,
        decode_document_base64, document_source, filename_from_url, infer_mimetype, max_bytes_for,
        prepare_document, redact_url_for_log, redact_urls_in_text, sanitize_filename,
        validate_caption, validate_media_url,
    };
    use crate::{config::MediaSettings, error::AppError};

    fn media() -> MediaSettings {
        MediaSettings {
            allowed_hosts: vec!["ha.example.com".to_owned()],
            max_bytes: 1024,
        }
    }

    #[test]
    fn media_url_must_be_https_on_an_allowed_host() {
        assert!(validate_media_url("https://ha.example.com/local/alarme/a.mp4", &media()).is_ok());
        assert!(validate_media_url("https://HA.example.com/a.jpg", &media()).is_ok());
        assert!(validate_media_url("http://ha.example.com/a.jpg", &media()).is_err());
        assert!(validate_media_url("https://evil.example/a.jpg", &media()).is_err());
        assert!(validate_media_url("https://ha.example.com.evil.io/a.jpg", &media()).is_err());
        assert!(validate_media_url("not a url", &media()).is_err());
        assert!(
            validate_media_url("https://ha.example.com/a.jpg", &MediaSettings::default()).is_err()
        );
    }

    #[test]
    fn caption_is_optional_and_bounded() {
        assert_eq!(validate_caption(None).unwrap(), None);
        assert_eq!(validate_caption(Some("  ".to_owned())).unwrap(), None);
        assert_eq!(
            validate_caption(Some(" Garagem ".to_owned()))
                .unwrap()
                .as_deref(),
            Some("Garagem")
        );
        assert!(validate_caption(Some("a".repeat(1025))).is_err());
    }

    #[test]
    fn image_content_types_are_accepted() {
        assert_eq!(
            accepted_content_type(MediaKind::Image, "image/jpeg").as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            accepted_content_type(MediaKind::Image, "image/jpg; charset=binary").as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            accepted_content_type(MediaKind::Image, "image/png").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            accepted_content_type(MediaKind::Image, "image/webp").as_deref(),
            Some("image/webp")
        );
        assert_eq!(
            accepted_content_type(MediaKind::Image, "application/octet-stream").as_deref(),
            Some("image/jpeg")
        );
        assert!(accepted_content_type(MediaKind::Image, "image/gif").is_none());
        assert!(accepted_content_type(MediaKind::Image, "text/html").is_none());
    }

    #[test]
    fn video_content_types_stay_mp4_only() {
        assert_eq!(
            accepted_content_type(MediaKind::Video, "video/mp4").as_deref(),
            Some("video/mp4")
        );
        assert_eq!(
            accepted_content_type(MediaKind::Video, "application/octet-stream").as_deref(),
            Some("video/mp4")
        );
        assert!(accepted_content_type(MediaKind::Video, "image/jpeg").is_none());
    }

    #[test]
    fn redacted_url_drops_query_and_fragment() {
        let url = reqwest::Url::parse(
            "https://ha.example.com/api/image_proxy/cam1?token=secret-value#frag",
        )
        .unwrap();
        let redacted = redact_url_for_log(&url);
        assert_eq!(redacted, "https://ha.example.com/api/image_proxy/cam1");
        assert!(!redacted.contains("token"));
        assert!(!redacted.contains("secret"));
    }

    #[test]
    fn redact_urls_in_text_strips_tokens() {
        let message = redact_urls_in_text(
            "error sending request for url (https://ha.example.com/api/image_proxy/x?token=abc): timeout",
        );
        assert!(!message.contains("token=abc"));
        assert_eq!(
            message,
            "error sending request for url ([redacted-url]): timeout"
        );
    }

    #[test]
    fn document_content_types_reject_html_and_keep_pdf() {
        assert_eq!(
            accepted_content_type(MediaKind::Document, "application/pdf").as_deref(),
            Some("application/pdf")
        );
        assert_eq!(
            accepted_content_type(MediaKind::Document, "application/octet-stream").as_deref(),
            Some("application/octet-stream")
        );
        assert!(accepted_content_type(MediaKind::Document, "text/html; charset=utf-8").is_none());
        assert_eq!(
            max_bytes_for(MediaKind::Document, &media()),
            DOCUMENT_MAX_BYTES
        );
        assert_eq!(max_bytes_for(MediaKind::Image, &media()), 1024);
        assert_eq!(max_bytes_for(MediaKind::Video, &media()), 1024);
    }

    #[test]
    fn document_base64_decodes_plain_and_data_url() {
        let pdf = b"%PDF-1.4 test";
        let encoded = STANDARD.encode(pdf);
        let (plain, mime) = decode_document_base64(&encoded, 1024).unwrap();
        assert_eq!(plain, pdf);
        assert!(mime.is_none());

        let data_url = format!("data:application/pdf;base64,{encoded}");
        let (from_url, mime) = decode_document_base64(&data_url, 1024).unwrap();
        assert_eq!(from_url, pdf);
        assert_eq!(mime.as_deref(), Some("application/pdf"));

        let wrapped = format!(
            "data:application/pdf;base64,{}\n{}",
            &encoded[..4],
            &encoded[4..]
        );
        let (from_wrapped, _) = decode_document_base64(&wrapped, 1024).unwrap();
        assert_eq!(from_wrapped, pdf);
    }

    #[test]
    fn document_base64_rejects_invalid_payloads() {
        assert!(matches!(
            decode_document_base64("%%%not-base64%%%", 1024),
            Err(AppError::InvalidRequest("Invalid document base64"))
        ));
        assert!(matches!(
            decode_document_base64("data:application/pdf,not-base64", 1024),
            Err(AppError::InvalidRequest("Invalid document base64"))
        ));
        assert!(matches!(
            decode_document_base64("data:application/pdf;base64", 1024),
            Err(AppError::InvalidRequest("Invalid document base64"))
        ));
    }

    #[test]
    fn document_base64_rejects_oversized_payloads() {
        let encoded = STANDARD.encode(vec![0u8; 16]);
        assert!(matches!(
            decode_document_base64(&encoded, 8),
            Err(AppError::InvalidRequest("Document is too large"))
        ));
        assert!(decode_document_base64(&encoded, 16).is_ok());
    }

    #[test]
    fn document_source_requires_exactly_one_of_base64_or_url() {
        assert!(matches!(
            document_source(None, None),
            Err(AppError::InvalidRequest("Provide data_base64 or url"))
        ));
        assert!(matches!(
            document_source(Some("  "), Some("")),
            Err(AppError::InvalidRequest("Provide data_base64 or url"))
        ));
        assert!(matches!(
            document_source(Some("abc"), Some("https://ha.example.com/a.pdf")),
            Err(AppError::InvalidRequest(
                "Provide either data_base64 or url, not both"
            ))
        ));
        assert_eq!(
            document_source(Some(" abc "), None).unwrap(),
            DocumentSource::Base64("abc".to_owned())
        );
        assert_eq!(
            document_source(None, Some(" https://ha.example.com/a.pdf ")).unwrap(),
            DocumentSource::Url("https://ha.example.com/a.pdf".to_owned())
        );
    }

    #[test]
    fn document_mimetype_prefers_magic_then_extension_then_fallback() {
        assert_eq!(
            infer_mimetype(None, b"%PDF-1.7", Some("notes.txt"), None),
            "application/pdf"
        );
        assert_eq!(
            infer_mimetype(None, b"not-a-pdf", Some("contrato.pdf"), None),
            "application/pdf"
        );
        assert_eq!(
            infer_mimetype(None, b"unknown-bytes", Some("arquivo"), None),
            "application/octet-stream"
        );
        assert_eq!(
            infer_mimetype(Some("Application/PDF"), b"unknown-bytes", None, None),
            "application/pdf"
        );
        assert_eq!(
            infer_mimetype(Some("not a mime"), b"%PDF-1.4", None, None),
            "application/pdf"
        );
    }

    #[test]
    fn document_filename_is_sanitized_or_derived() {
        let pdf = prepare_document(
            b"%PDF-1.4".to_vec(),
            None,
            Some(" /tmp/contrato.pdf "),
            None,
            None,
            1024,
        )
        .unwrap();
        assert_eq!(pdf.filename, "contrato.pdf");
        assert_eq!(pdf.mimetype, "application/pdf");

        let derived = prepare_document(b"%PDF-1.4".to_vec(), None, None, None, None, 1024).unwrap();
        assert_eq!(derived.filename, "documento.pdf");

        let fallback =
            prepare_document(b"xyz".to_vec(), None, Some(".."), None, None, 1024).unwrap();
        assert_eq!(fallback.filename, "documento");
        assert_eq!(fallback.mimetype, "application/octet-stream");

        let from_url = filename_from_url(
            &reqwest::Url::parse("https://ha.example.com/files/orcamento.pdf?token=secret")
                .unwrap(),
        );
        assert_eq!(from_url.as_deref(), Some("orcamento.pdf"));

        assert!(sanitize_filename("pasta/../segredo\n.pdf").as_deref() == Some("segredo.pdf"));
        assert!(sanitize_filename("").is_none());
    }
}
