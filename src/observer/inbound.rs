use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::Serialize;
use tracing::{info, warn};
use whatsapp_rust::prelude::{MessageContext, MessageExt};

use super::{inbound_text, webhook::resolve_sender_phone};
use crate::{
    assistant::{AssistantGate, HistoryMessage, spawn_webhook, to_chrono},
    config::InboundWebhook,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InboundMessagePayload {
    pub event: &'static str,
    pub message_id: String,
    pub is_group: bool,
    pub chat_id: String,
    pub sender_id: String,
    pub sender_phone: Option<String>,
    pub sender_name: String,
    pub text: String,
    pub timestamp: String,
}

#[allow(clippy::too_many_arguments)]
pub fn build_inbound_payload(
    message_id: String,
    is_group: bool,
    chat_id: String,
    sender_id: String,
    sender_phone: Option<String>,
    sender_name: String,
    text: String,
    timestamp: String,
) -> InboundMessagePayload {
    InboundMessagePayload {
        event: "inbound_message",
        message_id,
        is_group,
        chat_id,
        sender_id,
        sender_phone,
        sender_name,
        text,
        timestamp,
    }
}

pub fn message_text(message: &whatsapp_rust::prelude::wa::Message) -> Option<String> {
    let base = message.get_base_message();
    inbound_text(base.text_content(), base.get_caption())
        .map(ToOwned::to_owned)
        .or_else(|| button_reply_text(base))
        .filter(|text| !text.trim().is_empty())
}

/// A direct message is diverted only while the assistant is waiting on that phone.
/// Groups, including button replies that arrive as group traffic, stay on the plantão path.
pub fn should_divert(is_group: bool, pending: bool) -> bool {
    !is_group && pending
}

pub fn synthetic_oncall_message(
    phone: &str,
    sender_name: &str,
    text: &str,
    now: DateTime<Utc>,
) -> InboundMessagePayload {
    let jid = format!("{phone}@s.whatsapp.net");
    build_inbound_payload(
        format!("assistant-{}-{phone}", now.timestamp_millis()),
        false,
        jid.clone(),
        jid,
        Some(phone.to_owned()),
        sender_name.to_owned(),
        text.to_owned(),
        now.to_rfc3339(),
    )
}

#[derive(Debug, Serialize)]
pub struct AssistantReplyPayload {
    pub event: &'static str,
    pub account: &'static str,
    pub role: &'static str,
    pub message: InboundMessagePayload,
    pub pending_phone: String,
    pub personal_messages: Vec<HistoryMessage>,
}

pub async fn dispatch_inbound(
    http: &Client,
    webhook: Option<&InboundWebhook>,
    ctx: &MessageContext,
    assistant: Option<&AssistantGate>,
) {
    if webhook.is_none() && assistant.is_none() {
        return;
    }
    if ctx.info.source.is_from_me {
        return;
    }
    let Some(text) = message_text(&ctx.message) else {
        return;
    };

    let payload = build_inbound_payload(
        ctx.info.id.clone(),
        ctx.info.source.is_group,
        ctx.info.source.chat.to_string(),
        ctx.info.source.sender.to_string(),
        resolve_sender_phone(ctx).await,
        ctx.info.push_name.clone(),
        text,
        ctx.info.timestamp.to_rfc3339(),
    );
    if !payload.is_group
        && let Some(assistant) = assistant
        && let Some(phone) = payload.sender_phone.as_deref()
    {
        let pending = match assistant.store.is_pending(phone, Utc::now()).await {
            Ok(pending) => pending,
            Err(error) => {
                warn!(error = %error, "Assistant pending check failed");
                false
            }
        };
        if should_divert(payload.is_group, pending) {
            let personal_messages = match assistant
                .store
                .history_for_phone(phone, Utc::now(), to_chrono(assistant.history))
                .await
            {
                Ok(messages) => messages,
                Err(error) => {
                    warn!(error = %error, "Personal history could not be loaded");
                    Vec::new()
                }
            };
            if let Some(webhook) = assistant.webhook.clone() {
                let message_id = payload.message_id.clone();
                let pending_phone = phone.to_owned();
                spawn_webhook(
                    http.clone(),
                    webhook,
                    AssistantReplyPayload {
                        event: "assistant_reply",
                        account: "primary",
                        role: "primary",
                        message: payload,
                        pending_phone,
                        personal_messages,
                    },
                    message_id,
                );
            } else {
                warn!(
                    message_id = %payload.message_id,
                    "Assistant reply was kept off the on-call webhook because the personal webhook is unset"
                );
            }
            return;
        }
    }

    let Some(webhook) = webhook else {
        return;
    };
    dispatch_inbound_webhook(http.clone(), webhook.clone(), payload);
}

pub fn button_reply_text(message: &whatsapp_rust::prelude::wa::Message) -> Option<String> {
    use whatsapp_rust::prelude::wa::message::{
        buttons_response_message, interactive_response_message,
    };

    if let Some(response) = message.buttons_response_message.as_option() {
        if let Some(id) = response
            .selected_button_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
        if let Some(buttons_response_message::Response::SelectedDisplayText(text)) =
            response.response.as_ref()
        {
            let text = text.trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        }
    }

    if let Some(response) = message.interactive_response_message.as_option()
        && let Some(
            interactive_response_message::InteractiveResponseMessage::NativeFlowResponseMessage(
                native,
            ),
        ) = response.interactive_response_message.as_ref()
        && let Some(text) = native.params_json.as_deref().and_then(reply_from_params)
    {
        return Some(text);
    }

    if let Some(response) = message.interactive_response_message.as_option()
        && let Some(body) = response.body.as_option()
        && let Some(text) = body
            .text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    {
        return Some(text.to_owned());
    }

    None
}

fn reply_from_params(params: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(params).ok()?;
    value
        .get("id")
        .and_then(|id| id.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            value
                .get("display_text")
                .and_then(|text| text.as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
}

pub fn dispatch_inbound_webhook(
    http: Client,
    webhook: InboundWebhook,
    payload: InboundMessagePayload,
) {
    tokio::spawn(async move {
        let message_id = payload.message_id.clone();
        match http
            .post(&webhook.url)
            .bearer_auth(&webhook.bearer_token)
            .json(&payload)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                info!(
                    message_id = %message_id,
                    status = %response.status(),
                    "Inbound message webhook delivered"
                );
            }
            Ok(response) => {
                warn!(
                    message_id = %message_id,
                    status = %response.status(),
                    "Inbound message webhook was rejected"
                );
            }
            Err(error) => {
                warn!(
                    message_id = %message_id,
                    error = %error,
                    "Inbound message webhook failed"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::{
        build_inbound_payload, button_reply_text, should_divert, synthetic_oncall_message,
    };

    #[test]
    fn only_a_pending_direct_message_leaves_the_on_call_path() {
        assert!(should_divert(false, true));
        assert!(!should_divert(false, false));
        assert!(!should_divert(true, true));
    }

    #[test]
    fn synthetic_oncall_message_matches_the_plantao_inbound_shape() {
        let now = DateTime::from_timestamp(1_762_000_000, 0).expect("time");
        let payload = synthetic_oncall_message("5551888888888", "Ana", "preciso falar", now);
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["event"], "inbound_message");
        assert_eq!(json["is_group"], false);
        assert_eq!(json["chat_id"], "5551888888888@s.whatsapp.net");
        assert_eq!(json["sender_phone"], "5551888888888");
        assert_eq!(json["sender_name"], "Ana");
        assert_eq!(json["text"], "preciso falar");
        assert!(
            json["message_id"]
                .as_str()
                .unwrap()
                .starts_with("assistant-")
        );
    }

    #[test]
    fn serializes_a_direct_inbound_message() {
        let payload = build_inbound_payload(
            "3EB0TEST".to_owned(),
            false,
            "5551888888888@s.whatsapp.net".to_owned(),
            "5551888888888@s.whatsapp.net".to_owned(),
            Some("5551888888888".to_owned()),
            "Carlos".to_owned(),
            "preciso de ajuda".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "event": "inbound_message",
                "message_id": "3EB0TEST",
                "is_group": false,
                "chat_id": "5551888888888@s.whatsapp.net",
                "sender_id": "5551888888888@s.whatsapp.net",
                "sender_phone": "5551888888888",
                "sender_name": "Carlos",
                "text": "preciso de ajuda",
                "timestamp": "2026-09-02T11:00:00+00:00"
            })
        );
    }

    #[test]
    fn serializes_a_group_inbound_message_with_missing_phone() {
        let payload = build_inbound_payload(
            "3EB0TEST".to_owned(),
            true,
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            None,
            "Ana".to_owned(),
            "olá".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["event"], "inbound_message");
        assert_eq!(json["is_group"], true);
        assert_eq!(json["sender_phone"], serde_json::Value::Null);
    }

    #[test]
    fn button_reply_prefers_the_button_id() {
        use whatsapp_rust::prelude::MessageField;
        use whatsapp_rust::prelude::wa::message::ButtonsResponseMessage;

        let message = whatsapp_rust::prelude::wa::Message {
            buttons_response_message: MessageField::some(ButtonsResponseMessage {
                selected_button_id: Some("accept".to_owned()),
                response: Some(
                    whatsapp_rust::prelude::wa::message::buttons_response_message::Response::SelectedDisplayText(
                        "Vou atender".to_owned(),
                    ),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(button_reply_text(&message).as_deref(), Some("accept"));
    }

    #[test]
    fn native_flow_reply_reads_the_id_from_params() {
        use whatsapp_rust::prelude::MessageField;
        use whatsapp_rust::prelude::wa::message::interactive_response_message::{
            InteractiveResponseMessage, NativeFlowResponseMessage,
        };

        let message = whatsapp_rust::prelude::wa::Message {
            interactive_response_message: MessageField::some(
                whatsapp_rust::prelude::wa::message::InteractiveResponseMessage {
                    interactive_response_message: Some(
                        InteractiveResponseMessage::NativeFlowResponseMessage(Box::new(
                            NativeFlowResponseMessage {
                                name: Some("quick_reply".to_owned()),
                                params_json: Some(
                                    r#"{"display_text":"Chamar outro","id":"handoff"}"#.to_owned(),
                                ),
                                version: Some(1),
                            },
                        )),
                    ),
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        assert_eq!(button_reply_text(&message).as_deref(), Some("handoff"));
    }
}
