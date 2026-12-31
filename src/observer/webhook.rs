use reqwest::Client;
use serde::Serialize;
use tracing::{info, warn};
use whatsapp_rust::prelude::{Jid, MessageContext};

use super::{Observer, ObserverStore};
use crate::{
    history::{Account, discard_if_non_conversational},
    inbound_media::{MediaMeta, extract_meta},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GroupMessagePayload {
    pub event: &'static str,
    pub message_id: String,
    pub group_id: String,
    pub sender_id: String,
    pub sender_phone: Option<String>,
    pub sender_name: String,
    pub text: String,
    pub timestamp: String,
    pub from_me: bool,
    #[serde(flatten)]
    pub media: MediaMeta,
}

#[allow(clippy::too_many_arguments)]
pub fn build_payload(
    message_id: String,
    group_id: String,
    sender_id: String,
    sender_phone: Option<String>,
    sender_name: String,
    text: String,
    timestamp: String,
    from_me: bool,
) -> GroupMessagePayload {
    GroupMessagePayload {
        event: "group_message",
        message_id,
        group_id,
        sender_id,
        sender_phone,
        sender_name,
        text,
        timestamp,
        from_me,
        media: MediaMeta::none(),
    }
}

pub fn phone_from_jids(sender: &Jid, sender_alt: Option<&Jid>) -> Option<String> {
    if sender.is_pn() {
        return Some(sender.user.to_string());
    }
    sender_alt
        .filter(|jid| jid.is_pn())
        .map(|jid| jid.user.to_string())
}

pub(crate) async fn resolve_sender_phone(ctx: &MessageContext) -> Option<String> {
    if let Some(phone) =
        phone_from_jids(&ctx.info.source.sender, ctx.info.source.sender_alt.as_ref())
    {
        return Some(phone);
    }

    match ctx.client.get_lid_pn_entry(&ctx.info.source.sender).await {
        Ok(Some(entry)) => Some(entry.phone_number.to_string()),
        Ok(None) => None,
        Err(error) => {
            warn!(error = %error, "Failed to resolve sender phone from LID mapping");
            None
        }
    }
}

pub async fn dispatch_if_watched(
    store: &ObserverStore,
    http: &Client,
    ctx: &MessageContext,
    text: Option<String>,
) {
    if discard_if_non_conversational(Account::Primary, ctx) {
        return;
    }
    if !ctx.info.source.is_group {
        return;
    }

    let group_id = ctx.info.source.chat.to_string();
    let Some(observer) = store.get(&group_id).await else {
        return;
    };
    let Some(text) = text.filter(|value| !value.trim().is_empty()) else {
        return;
    };

    let mut payload = build_payload(
        ctx.info.id.clone(),
        group_id,
        ctx.info.source.sender.to_string(),
        resolve_sender_phone(ctx).await,
        ctx.info.push_name.clone(),
        text,
        ctx.info.timestamp.to_rfc3339(),
        ctx.info.source.is_from_me,
    );
    payload.media = extract_meta(&ctx.message);
    dispatch_webhook(http.clone(), observer, payload);
}

pub fn dispatch_webhook(http: Client, observer: Observer, payload: GroupMessagePayload) {
    tokio::spawn(async move {
        let group_id = observer.group_id.clone();
        let message_id = payload.message_id.clone();
        match http
            .post(&observer.url)
            .bearer_auth(&observer.bearer_token)
            .json(&payload)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                info!(
                    group_id = %group_id,
                    message_id = %message_id,
                    status = %response.status(),
                    "Group message webhook delivered"
                );
            }
            Ok(response) => {
                warn!(
                    group_id = %group_id,
                    message_id = %message_id,
                    status = %response.status(),
                    "Group message webhook was rejected"
                );
            }
            Err(error) => {
                warn!(
                    group_id = %group_id,
                    message_id = %message_id,
                    error = %error,
                    "Group message webhook failed"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{build_payload, phone_from_jids};
    use crate::inbound_media::MediaMeta;
    use whatsapp_rust::prelude::Jid;

    #[test]
    fn prefers_phone_jid_then_sender_alt() {
        let phone = Jid::pn("5551999999999");
        let lid = Jid::lid("140535792717872");
        assert_eq!(
            phone_from_jids(&phone, None).as_deref(),
            Some("5551999999999")
        );
        assert_eq!(
            phone_from_jids(&lid, Some(&phone)).as_deref(),
            Some("5551999999999")
        );
        assert_eq!(phone_from_jids(&lid, None), None);
        assert_eq!(phone_from_jids(&lid, Some(&lid)), None);
    }

    #[test]
    fn serializes_a_stable_group_message_payload() {
        let payload = build_payload(
            "3EB0TEST".to_owned(),
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            Some("5551999999999".to_owned()),
            "Ana".to_owned(),
            "olá".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
            false,
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "event": "group_message",
                "message_id": "3EB0TEST",
                "group_id": "120363021033254949@g.us",
                "sender_id": "140535792717872:80@lid",
                "sender_phone": "5551999999999",
                "sender_name": "Ana",
                "text": "olá",
                "timestamp": "2026-09-02T11:00:00+00:00",
                "from_me": false,
                "has_media": false,
                "media_type": null,
                "filename": null,
                "mimetype": null,
                "size": null
            })
        );
    }

    #[test]
    fn serializes_missing_sender_phone_as_null() {
        let payload = build_payload(
            "3EB0TEST".to_owned(),
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            None,
            "Ana".to_owned(),
            "olá".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
            false,
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["sender_phone"], serde_json::Value::Null);
        assert_eq!(json["has_media"], false);
    }

    #[test]
    fn serializes_document_fields_on_group_payload() {
        let mut payload = build_payload(
            "3EB0DOC".to_owned(),
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            Some("5551999999999".to_owned()),
            "Ana".to_owned(),
            "[documento: contrato.pdf]".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
            false,
        );
        payload.media = MediaMeta {
            has_media: true,
            media_type: Some("document".to_owned()),
            filename: Some("contrato.pdf".to_owned()),
            mimetype: Some("application/pdf".to_owned()),
            size: Some(4096),
        };
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["event"], "group_message");
        assert_eq!(json["has_media"], true);
        assert_eq!(json["media_type"], "document");
        assert_eq!(json["filename"], "contrato.pdf");
        assert_eq!(json["mimetype"], "application/pdf");
        assert_eq!(json["size"], 4096);
    }
}
