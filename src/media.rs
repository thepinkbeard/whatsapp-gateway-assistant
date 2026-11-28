use std::time::Duration;

use tracing::warn;

use crate::{config::MediaSettings, error::AppError};

const MEDIA_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_CAPTION_CHARS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Image,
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
            }));
        }
    };
    if response
        .content_length()
        .is_some_and(|length| length as usize > media.max_bytes)
    {
        return Err(AppError::InvalidRequest(match kind {
            MediaKind::Video => "Video is too large",
            MediaKind::Image => "Image is too large",
        }));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        warn!(error = %redact_urls_in_text(&error.to_string()), "media download interrupted");
        AppError::MediaDownloadFailed
    })? {
        if bytes.len() + chunk.len() > media.max_bytes {
            return Err(AppError::InvalidRequest(match kind {
                MediaKind::Video => "Video is too large",
                MediaKind::Image => "Image is too large",
            }));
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
    }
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
    use super::{
        MediaKind, accepted_content_type, redact_url_for_log, redact_urls_in_text,
        validate_caption, validate_media_url,
    };
    use crate::config::MediaSettings;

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
}
