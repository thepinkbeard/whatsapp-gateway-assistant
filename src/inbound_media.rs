//! Inbound WhatsApp media: metadata for webhooks/history, and the CDN keys
//! needed to download and decrypt later. File bytes are never stored; they
//! are fetched from WhatsApp on demand while the 24-hour history window lasts.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use whatsapp_rust::download::{DownloadParams, MediaType};
use whatsapp_rust::prelude::wa::Message as WaMessage;

use crate::{error::AppError, observer::unwrap_inbound_message};

/// Decoded inbound media accepted by `download_media` / `GET /message/{id}/media`.
/// Same 20 MiB cap as `DOCUMENT_MAX_BYTES` on the send-document path.
pub const INBOUND_MEDIA_MAX_BYTES: usize = 20 * 1024 * 1024;
/// JSON that carries a 20 MiB file as base64. 20 MiB * 4/3 ≈ 26.7 MiB, plus
/// the JSON wrapper. Documented so a reverse proxy is not set below this.
pub const INBOUND_MEDIA_MAX_BODY_BYTES: usize = 30 * 1024 * 1024;

/// Public attachment fields added to webhooks and `get_recent_messages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaMeta {
    pub has_media: bool,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
}

impl MediaMeta {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn from_stored(stored: &StoredMedia) -> Self {
        Self {
            has_media: true,
            media_type: Some(stored.media_type.clone()),
            filename: stored.filename.clone(),
            mimetype: stored.mimetype.clone(),
            size: stored.size,
        }
    }
}

/// CDN fields kept so a later download does not need the original protobuf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMedia {
    pub media_type: String,
    pub filename: Option<String>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
    pub direct_path: Option<String>,
    pub media_key: Option<Vec<u8>>,
    pub file_sha256: Option<Vec<u8>>,
    pub file_enc_sha256: Option<Vec<u8>>,
    pub file_length: Option<u64>,
}

impl StoredMedia {
    pub fn meta(&self) -> MediaMeta {
        MediaMeta::from_stored(self)
    }

    pub fn download_params(&self) -> Result<DownloadParams, AppError> {
        let direct_path = self
            .direct_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(AppError::MediaDownloadFailed)?;
        let media_key = self
            .media_key
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(AppError::MediaDownloadFailed)?;
        let file_sha256 = self
            .file_sha256
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(AppError::MediaDownloadFailed)?;
        let file_enc_sha256 = self
            .file_enc_sha256
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(AppError::MediaDownloadFailed)?;
        Ok(DownloadParams::encrypted(
            direct_path,
            media_key,
            file_sha256,
            file_enc_sha256,
            self.file_length.or(self.size).unwrap_or(0),
            wa_media_type(&self.media_type)?,
        ))
    }
}

/// Successful download returned by MCP and HTTP.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DownloadedInboundMedia {
    pub message_id: String,
    pub data_base64: String,
    pub filename: String,
    pub mimetype: String,
    pub size: u64,
    pub media_type: String,
}

pub fn extract_media(message: &WaMessage) -> Option<StoredMedia> {
    let base = unwrap_inbound_message(message);
    if let Some(document) = base.document_message.as_option() {
        return Some(from_parts(
            "document",
            document.file_name.clone(),
            document.mimetype.clone(),
            document.file_length,
            document.direct_path.clone(),
            document.media_key.clone(),
            document.file_sha256.clone(),
            document.file_enc_sha256.clone(),
        ));
    }
    if let Some(image) = base.image_message.as_option() {
        return Some(from_parts(
            "image",
            None,
            image.mimetype.clone(),
            image.file_length,
            image.direct_path.clone(),
            image.media_key.clone(),
            image.file_sha256.clone(),
            image.file_enc_sha256.clone(),
        ));
    }
    if let Some(video) = base
        .video_message
        .as_option()
        .or_else(|| base.ptv_message.as_option())
    {
        return Some(from_parts(
            "video",
            None,
            video.mimetype.clone(),
            video.file_length,
            video.direct_path.clone(),
            video.media_key.clone(),
            video.file_sha256.clone(),
            video.file_enc_sha256.clone(),
        ));
    }
    if let Some(audio) = base.audio_message.as_option() {
        return Some(from_parts(
            "audio",
            None,
            audio.mimetype.clone(),
            audio.file_length,
            audio.direct_path.clone(),
            audio.media_key.clone(),
            audio.file_sha256.clone(),
            audio.file_enc_sha256.clone(),
        ));
    }
    if let Some(sticker) = base.sticker_message.as_option() {
        return Some(from_parts(
            "sticker",
            None,
            sticker.mimetype.clone(),
            sticker.file_length,
            sticker.direct_path.clone(),
            sticker.media_key.clone(),
            sticker.file_sha256.clone(),
            sticker.file_enc_sha256.clone(),
        ));
    }
    None
}

pub fn extract_meta(message: &WaMessage) -> MediaMeta {
    extract_media(message)
        .as_ref()
        .map(StoredMedia::meta)
        .unwrap_or_else(MediaMeta::none)
}

pub fn declared_size(media: &StoredMedia) -> Option<u64> {
    media.size.or(media.file_length)
}

pub fn ensure_within_limit(size: u64) -> Result<(), AppError> {
    if size > INBOUND_MEDIA_MAX_BYTES as u64 {
        Err(AppError::MediaTooLarge)
    } else {
        Ok(())
    }
}

pub fn encode_download(
    message_id: String,
    media: &StoredMedia,
    bytes: Vec<u8>,
) -> Result<DownloadedInboundMedia, AppError> {
    ensure_within_limit(bytes.len() as u64)?;
    if bytes.is_empty() {
        return Err(AppError::MediaDownloadFailed);
    }
    let size = bytes.len() as u64;
    let data_base64 = STANDARD.encode(&bytes);
    if data_base64.len() > INBOUND_MEDIA_MAX_BODY_BYTES {
        return Err(AppError::MediaTooLarge);
    }
    Ok(DownloadedInboundMedia {
        message_id,
        data_base64,
        filename: download_filename(media),
        mimetype: media
            .mimetype
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_owned()),
        size,
        media_type: media.media_type.clone(),
    })
}

pub fn download_filename(media: &StoredMedia) -> String {
    if let Some(name) = media
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return name.to_owned();
    }
    match media.media_type.as_str() {
        "image" => "imagem.jpg".to_owned(),
        "video" => "video.mp4".to_owned(),
        "audio" => "audio.ogg".to_owned(),
        "sticker" => "figurinha.webp".to_owned(),
        "document" => "documento".to_owned(),
        _ => "arquivo".to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
fn from_parts(
    media_type: &str,
    filename: Option<String>,
    mimetype: Option<String>,
    file_length: Option<u64>,
    direct_path: Option<String>,
    media_key: Option<Vec<u8>>,
    file_sha256: Option<Vec<u8>>,
    file_enc_sha256: Option<Vec<u8>>,
) -> StoredMedia {
    StoredMedia {
        media_type: media_type.to_owned(),
        filename: filename.and_then(non_empty),
        mimetype: mimetype.and_then(non_empty),
        size: file_length,
        direct_path: direct_path.and_then(non_empty),
        media_key,
        file_sha256,
        file_enc_sha256,
        file_length,
    }
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn wa_media_type(media_type: &str) -> Result<MediaType, AppError> {
    match media_type {
        "image" => Ok(MediaType::Image),
        "video" => Ok(MediaType::Video),
        "audio" => Ok(MediaType::Audio),
        "document" => Ok(MediaType::Document),
        "sticker" => Ok(MediaType::Sticker),
        _ => Err(AppError::MediaDownloadFailed),
    }
}

/// Display body for captionless inbound media, matching history placeholders.
pub fn media_placeholder(message: &WaMessage) -> Option<String> {
    crate::history::describe(message).and_then(|(kind, text)| {
        matches!(kind, "image" | "video" | "audio" | "document" | "sticker").then_some(text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::prelude::MessageField;
    use whatsapp_rust::prelude::wa;

    fn document_message() -> wa::Message {
        wa::Message {
            document_message: MessageField::some(wa::message::DocumentMessage {
                file_name: Some("contrato.pdf".to_owned()),
                mimetype: Some("application/pdf".to_owned()),
                file_length: Some(1234),
                direct_path: Some("/v/t62/contrato".to_owned()),
                media_key: Some(vec![1; 32]),
                file_sha256: Some(vec![2; 32]),
                file_enc_sha256: Some(vec![3; 32]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn extracts_document_metadata_and_keys() {
        let media = extract_media(&document_message()).expect("document");
        assert_eq!(media.media_type, "document");
        assert_eq!(media.filename.as_deref(), Some("contrato.pdf"));
        assert_eq!(media.mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(media.size, Some(1234));
        assert_eq!(media.direct_path.as_deref(), Some("/v/t62/contrato"));
        assert!(media.download_params().is_ok());
        let meta = media.meta();
        assert!(meta.has_media);
        assert_eq!(meta.media_type.as_deref(), Some("document"));
    }

    #[test]
    fn extracts_document_inside_caption_wrapper() {
        let wrapped = wa::Message {
            document_with_caption_message: MessageField::some(wa::message::FutureProofMessage {
                message: MessageField::some(document_message()),
            }),
            ..Default::default()
        };
        let media = extract_media(&wrapped).expect("wrapped document");
        assert_eq!(media.filename.as_deref(), Some("contrato.pdf"));
        assert_eq!(
            extract_meta(&wa::Message {
                conversation: Some("oi".to_owned()),
                ..Default::default()
            }),
            MediaMeta::none()
        );
    }

    #[test]
    fn extracts_image_audio_and_sticker_types() {
        let image = wa::Message {
            image_message: MessageField::some(wa::message::ImageMessage {
                mimetype: Some("image/jpeg".to_owned()),
                file_length: Some(10),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(extract_media(&image).unwrap().media_type, "image");

        let audio = wa::Message {
            audio_message: MessageField::some(wa::message::AudioMessage {
                mimetype: Some("audio/ogg; codecs=opus".to_owned()),
                file_length: Some(20),
                ptt: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(extract_media(&audio).unwrap().media_type, "audio");

        let sticker = wa::Message {
            sticker_message: MessageField::some(wa::message::StickerMessage {
                mimetype: Some("image/webp".to_owned()),
                file_length: Some(30),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(extract_media(&sticker).unwrap().media_type, "sticker");
    }

    #[test]
    fn size_limit_is_twenty_mebibytes() {
        assert!(ensure_within_limit(INBOUND_MEDIA_MAX_BYTES as u64).is_ok());
        assert!(matches!(
            ensure_within_limit(INBOUND_MEDIA_MAX_BYTES as u64 + 1),
            Err(AppError::MediaTooLarge)
        ));
        let media = extract_media(&document_message()).unwrap();
        let too_big = vec![0; INBOUND_MEDIA_MAX_BYTES + 1];
        assert!(matches!(
            encode_download("3EB0".to_owned(), &media, too_big),
            Err(AppError::MediaTooLarge)
        ));
        let encoded = encode_download("3EB0".to_owned(), &media, b"%PDF-1.4".to_vec()).unwrap();
        assert_eq!(encoded.filename, "contrato.pdf");
        assert_eq!(encoded.mimetype, "application/pdf");
        assert_eq!(encoded.size, 8);
        assert_eq!(encoded.media_type, "document");
        assert_eq!(encoded.data_base64, STANDARD.encode(b"%PDF-1.4"));
        assert!(encoded.data_base64.len() < INBOUND_MEDIA_MAX_BODY_BYTES);
    }

    #[test]
    fn missing_keys_cannot_build_download_params() {
        let mut media = extract_media(&document_message()).unwrap();
        media.media_key = None;
        assert!(matches!(
            media.download_params(),
            Err(AppError::MediaDownloadFailed)
        ));
    }

    #[test]
    fn download_json_stays_under_the_documented_body_budget() {
        // 20 MiB of zeros encodes to a bit under 27 MiB of base64; the JSON
        // wrapper still fits in the 30 MiB budget used by send_document.
        let max_b64 = INBOUND_MEDIA_MAX_BYTES.div_ceil(3) * 4;
        assert!(max_b64 < INBOUND_MEDIA_MAX_BODY_BYTES);
        assert!(max_b64 > 26 * 1024 * 1024);
    }
}
