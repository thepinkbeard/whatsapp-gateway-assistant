use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use whatsapp_rust::prelude::wa::{ContextInfo, Message as WaMessage};
use whatsapp_rust::prelude::{Jid, MessageContext, MessageExt};

use super::{inbound_text, webhook::resolve_sender_phone};
use crate::{
    assistant::{AssistantGate, HistoryMessage, spawn_webhook, to_chrono},
    checkin::{self, CheckinGate},
    config::InboundWebhook,
    history::{Account, MessageHistory, discard_if_non_conversational, quoted_sender_phone},
    inbound_media::{MediaMeta, extract_meta},
    takeover::{IncomingAction, TakeoverGate},
    whatsapp::service::normalize_phone,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotedMessagePayload {
    pub message_id: String,
    pub sender_id: Option<String>,
    pub sender_phone: Option<String>,
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundMessagePayload {
    pub event: String,
    pub message_id: String,
    pub is_group: bool,
    pub chat_id: String,
    pub sender_id: String,
    pub sender_phone: Option<String>,
    pub sender_name: String,
    pub text: String,
    pub timestamp: String,
    pub mentioned_me: bool,
    pub mentioned_jids: Vec<String>,
    pub replied_to_me: bool,
    pub quote: Option<QuotedMessagePayload>,
    #[serde(flatten)]
    pub media: MediaMeta,
    /// Set when the gateway resumes the assistant after a human went silent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed_after_human_timeout: bool,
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
    build_inbound_payload_with_context(
        message_id,
        is_group,
        chat_id,
        sender_id,
        sender_phone,
        sender_name,
        text,
        timestamp,
        false,
        Vec::new(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_inbound_payload_with_context(
    message_id: String,
    is_group: bool,
    chat_id: String,
    sender_id: String,
    sender_phone: Option<String>,
    sender_name: String,
    text: String,
    timestamp: String,
    mentioned_me: bool,
    mentioned_jids: Vec<String>,
    quote: Option<QuotedMessagePayload>,
) -> InboundMessagePayload {
    InboundMessagePayload {
        event: "inbound_message".to_owned(),
        message_id,
        is_group,
        chat_id,
        sender_id,
        sender_phone,
        sender_name,
        text,
        timestamp,
        mentioned_me,
        mentioned_jids,
        replied_to_me: false,
        quote,
        media: MediaMeta::none(),
        resumed_after_human_timeout: false,
    }
}

impl InboundMessagePayload {
    pub fn with_human_timeout_marker(mut self) -> Self {
        self.resumed_after_human_timeout = true;
        self
    }
}

pub fn apply_media(payload: &mut InboundMessagePayload, media: MediaMeta) {
    payload.media = media;
}

pub fn message_text(message: &WaMessage) -> Option<String> {
    let base = unwrap_inbound_message(message);
    inbound_text(base.text_content(), base.get_caption())
        .map(ToOwned::to_owned)
        .or_else(|| button_reply_text(base))
        .filter(|text| !text.trim().is_empty())
}

/// Peel FutureProof / device-sent wrappers the same way Baileys
/// `normalizeMessageContent` and wacore's send-path `unwrap_message` do.
///
/// `MessageExt::get_base_message` only peels a short fixed list once. Free text
/// that arrives as `associatedChildMessage`, `botInvokeMessage`, `spoilerMessage`,
/// nested ephemeral/view-once combinations, etc. otherwise looks empty and was
/// dropped with no log.
pub fn unwrap_inbound_message(message: &WaMessage) -> &WaMessage {
    let mut current = message;
    for _ in 0..40 {
        let next = future_proof_inner(current).or_else(|| {
            current
                .device_sent_message
                .as_option()
                .and_then(|wrapper| wrapper.message.as_option())
        });
        let Some(next) = next else {
            break;
        };
        current = next;
    }
    current
}

fn future_proof_inner(message: &WaMessage) -> Option<&WaMessage> {
    // Order matches Baileys normalizeMessageContent + wacore send unwrap_message.
    [
        message.ephemeral_message.as_option(),
        message.view_once_message.as_option(),
        message.document_with_caption_message.as_option(),
        message.view_once_message_v2.as_option(),
        message.view_once_message_v2_extension.as_option(),
        message.edited_message.as_option(),
        message.associated_child_message.as_option(),
        message.group_status_message.as_option(),
        message.group_status_message_v2.as_option(),
        message.group_status_mention_message.as_option(),
        message.status_add_yours.as_option(),
        message.status_mention_message.as_option(),
        message.question_message.as_option(),
        message.question_reply_message.as_option(),
        message.spoiler_message.as_option(),
        message.lottie_sticker_message.as_option(),
        message.limit_sharing_message.as_option(),
        message.newsletter_admin_profile_message.as_option(),
        message.newsletter_admin_profile_message_v2.as_option(),
        message.poll_creation_message_v4.as_option(),
        message.poll_creation_option_image_message.as_option(),
        message.event_cover_image.as_option(),
        message.group_mentioned_message.as_option(),
        message.bot_invoke_message.as_option(),
    ]
    .into_iter()
    .find_map(|wrapper| wrapper.and_then(|w| w.message.as_option()))
}

/// Compact list of set protobuf fields (no bodies) for discard logs.
pub fn message_shape(message: &WaMessage) -> String {
    let flags: [(&str, bool); 20] = [
        ("conversation", message.conversation.is_some()),
        ("extended_text", message.extended_text_message.is_set()),
        ("ephemeral", message.ephemeral_message.is_set()),
        ("device_sent", message.device_sent_message.is_set()),
        (
            "associated_child",
            message.associated_child_message.is_set(),
        ),
        ("bot_invoke", message.bot_invoke_message.is_set()),
        ("spoiler", message.spoiler_message.is_set()),
        ("view_once", message.view_once_message.is_set()),
        ("view_once_v2", message.view_once_message_v2.is_set()),
        (
            "view_once_v2_ext",
            message.view_once_message_v2_extension.is_set(),
        ),
        ("edited", message.edited_message.is_set()),
        (
            "buttons_response",
            message.buttons_response_message.is_set(),
        ),
        (
            "interactive_response",
            message.interactive_response_message.is_set(),
        ),
        (
            "template_button_reply",
            message.template_button_reply_message.is_set(),
        ),
        ("image", message.image_message.is_set()),
        ("video", message.video_message.is_set()),
        ("audio", message.audio_message.is_set()),
        ("document", message.document_message.is_set()),
        ("reaction", message.reaction_message.is_set()),
        ("protocol", message.protocol_message.is_set()),
    ];
    let parts: Vec<&str> = flags
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect();
    if parts.is_empty() {
        "empty".to_owned()
    } else {
        parts.join(",")
    }
}

fn log_inbound_discard(ctx: &MessageContext, reason: &'static str, shape: Option<&str>) {
    match shape {
        Some(shape) => info!(
            message_id = %ctx.info.id,
            chat_id = %ctx.info.source.chat,
            sender_id = %ctx.info.source.sender,
            reason,
            message_shape = %shape,
            "Inbound message discarded"
        ),
        None => info!(
            message_id = %ctx.info.id,
            chat_id = %ctx.info.source.chat,
            sender_id = %ctx.info.source.sender,
            reason,
            "Inbound message discarded"
        ),
    }
}

/// A direct message is diverted only while the assistant is waiting on that phone.
/// Groups, including button replies that arrive as group traffic, stay on the plantão path.
pub fn should_divert(is_group: bool, pending: bool) -> bool {
    !is_group && pending
}

/// Check-in wins over the personal assistant so an armed check-in reply never
/// reaches the on-call webhook. Groups stay on the plantão path.
pub fn inbound_route(
    is_group: bool,
    checkin_pending: bool,
    assistant_pending: bool,
) -> InboundRoute {
    if !is_group && checkin_pending {
        InboundRoute::Checkin
    } else if should_divert(is_group, assistant_pending) {
        InboundRoute::Assistant
    } else {
        InboundRoute::OnCall
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboundRoute {
    Checkin,
    Assistant,
    OnCall,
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

#[derive(Debug, Serialize)]
pub struct CheckinReplyPayload {
    pub event: &'static str,
    pub message: InboundMessagePayload,
    pub pending_phone: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn dispatch_inbound(
    http: &Client,
    webhook: Option<&InboundWebhook>,
    ctx: &MessageContext,
    assistant: Option<&AssistantGate>,
    checkin: Option<&CheckinGate>,
    history: &MessageHistory,
    takeover: Option<&TakeoverGate>,
    text: Option<String>,
) {
    if discard_if_non_conversational(Account::Primary, ctx) {
        return;
    }
    if webhook.is_none() && assistant.is_none() && checkin.is_none() {
        log_inbound_discard(ctx, "unconfigured", None);
        return;
    }
    if ctx.info.source.is_from_me {
        log_inbound_discard(ctx, "from_me", None);
        return;
    }
    let Some(text) = text.filter(|value| !value.trim().is_empty()) else {
        let shape = message_shape(&ctx.message);
        log_inbound_discard(ctx, "no_extractable_text", Some(&shape));
        return;
    };

    let sender_phone = match resolve_sender_phone(ctx).await {
        Some(phone) => Some(phone),
        None if ctx.info.source.is_group => None,
        None => quoted_sender_phone(history, Account::Primary, ctx, true).await,
    };
    let mentioned_jids = mentioned_jids(&ctx.message);
    let mentioned_me = mentioned_account(ctx, &mentioned_jids).await;
    let quote = quoted_context(ctx, history).await;
    let replied_to_me = replied_account(ctx, history, quote.as_ref()).await;
    let mut payload = build_inbound_payload_with_context(
        ctx.info.id.clone(),
        ctx.info.source.is_group,
        ctx.info.source.chat.to_string(),
        ctx.info.source.sender.to_string(),
        sender_phone,
        ctx.info.push_name.clone(),
        text,
        ctx.info.timestamp.to_rfc3339(),
        mentioned_me,
        mentioned_jids,
        quote,
    );
    payload.replied_to_me = replied_to_me;
    apply_media(&mut payload, extract_meta(&ctx.message));
    if let Some(takeover) = takeover {
        match takeover.decide_inbound(&payload, Utc::now()).await {
            IncomingAction::Hold => {
                takeover.hold(payload, Utc::now()).await;
                return;
            }
            IncomingAction::ReleaseAfterHours => {
                if let Some(phone) = payload
                    .sender_phone
                    .as_deref()
                    .and_then(|phone| normalize_phone(phone).ok())
                {
                    let held = takeover.release_after_hours(&phone).await;
                    if let Some(webhook) = webhook {
                        for held_payload in held {
                            dispatch_inbound_webhook(http.clone(), webhook.clone(), held_payload);
                        }
                    }
                }
            }
            IncomingAction::Forward => {}
        }
    }
    if !payload.is_group
        && let Some(phone) = payload.sender_phone.clone()
    {
        let checkin_pending = match checkin {
            Some(checkin) => match checkin.store.is_pending(&phone, Utc::now()).await {
                Ok(pending) => pending,
                Err(error) => {
                    warn!(error = %error, "Check-in pending check failed");
                    false
                }
            },
            None => false,
        };
        if inbound_route(payload.is_group, checkin_pending, false) == InboundRoute::Checkin {
            if let Some(webhook) = checkin.and_then(|gate| gate.webhook.clone()) {
                let message_id = payload.message_id.clone();
                checkin::spawn_webhook(
                    http.clone(),
                    webhook,
                    CheckinReplyPayload {
                        event: "checkin_reply",
                        message: payload,
                        pending_phone: phone,
                    },
                    message_id,
                );
            } else {
                warn!(
                    message_id = %payload.message_id,
                    "Check-in reply was kept off the on-call webhook because the check-in webhook is unset"
                );
            }
            return;
        }
    }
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
        log_inbound_discard(ctx, "missing_inbound_webhook", None);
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

    if let Some(response) = message.template_button_reply_message.as_option() {
        for value in [&response.selected_id, &response.selected_display_text] {
            if let Some(text) = value
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                return Some(text.to_owned());
            }
        }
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

/// Id of the message this one quotes (`context_info.stanza_id`), for a direct
/// reply or a button tap. Wrappers such as ephemeral are peeled first.
/// Empty ids are treated as absent.
pub(crate) fn quoted_stanza_id(message: &WaMessage) -> Option<String> {
    let message = unwrap_inbound_message(message);
    macro_rules! from {
        ($field:ident) => {
            message
                .$field
                .as_option()
                .and_then(|inner| inner.context_info.as_option())
                .and_then(|context| {
                    context
                        .stanza_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                })
        };
    }
    from!(interactive_response_message)
        .or_else(|| from!(buttons_response_message))
        .or_else(|| from!(extended_text_message))
        .or_else(|| from!(template_button_reply_message))
        .or_else(|| from!(image_message))
        .or_else(|| from!(video_message))
        .or_else(|| from!(audio_message))
        .or_else(|| from!(document_message))
        .or_else(|| from!(sticker_message))
        .map(str::to_owned)
}

fn message_context_info(message: &WaMessage) -> Option<&ContextInfo> {
    let message = unwrap_inbound_message(message);
    macro_rules! from {
        ($field:ident) => {
            message
                .$field
                .as_option()
                .and_then(|inner| inner.context_info.as_option())
        };
    }
    from!(interactive_response_message)
        .or_else(|| from!(buttons_response_message))
        .or_else(|| from!(extended_text_message))
        .or_else(|| from!(template_button_reply_message))
        .or_else(|| from!(image_message))
        .or_else(|| from!(video_message))
        .or_else(|| from!(audio_message))
        .or_else(|| from!(document_message))
        .or_else(|| from!(sticker_message))
}

pub fn mentioned_jids(message: &WaMessage) -> Vec<String> {
    message_context_info(message)
        .map(|context| {
            context
                .mentioned_jid
                .iter()
                .map(|jid| jid.trim().to_owned())
                .filter(|jid| !jid.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn jid_matches_account(mentioned: &str, own_pn: Option<&Jid>, own_lid: Option<&Jid>) -> bool {
    let Ok(mentioned) = mentioned.trim().parse::<Jid>() else {
        return false;
    };
    own_pn.is_some_and(|own| same_account_jid(&mentioned, own))
        || own_lid.is_some_and(|own| same_account_jid(&mentioned, own))
}

fn same_account_jid(left: &Jid, right: &Jid) -> bool {
    left.user == right.user
        && ((left.is_pn() && right.is_pn()) || (left.is_lid() && right.is_lid()))
}

fn phones_match(left: &str, right: &str) -> bool {
    match (normalize_phone(left), normalize_phone(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left.trim() == right.trim() && !left.trim().is_empty(),
    }
}

fn phone_matches_own_pn(phone: &str, own_pn: Option<&Jid>) -> bool {
    own_pn.is_some_and(|own| phones_match(phone, own.user.as_str()))
}

/// Match a quoted sender against this session's phone-number JID, LID, or phone.
///
/// PN comparison also accepts the Brazilian ninth-digit pair, because
/// `normalize_phone` stores `555126361529` while WhatsApp may register
/// `5551926361529`.
pub fn quote_sender_matches_account(
    sender_id: Option<&str>,
    sender_phone: Option<&str>,
    own_pn: Option<&Jid>,
    own_lid: Option<&Jid>,
) -> bool {
    if let Some(sender_id) = sender_id.map(str::trim).filter(|value| !value.is_empty()) {
        if jid_matches_account(sender_id, own_pn, own_lid) {
            return true;
        }
        if let Ok(parsed) = sender_id.parse::<Jid>()
            && parsed.is_pn()
            && phone_matches_own_pn(parsed.user.as_str(), own_pn)
        {
            return true;
        }
    }
    sender_phone
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some_and(|phone| phone_matches_own_pn(phone, own_pn))
}

/// Group reply to a message this primary session sent. Own echoes never match.
pub fn group_replied_to_me(
    from_me: bool,
    is_group: bool,
    quote: Option<&QuotedMessagePayload>,
    quoted_from_me: bool,
    own_pn: Option<&Jid>,
    own_lid: Option<&Jid>,
) -> bool {
    if from_me || !is_group {
        return false;
    }
    let Some(quote) = quote else {
        return false;
    };
    quoted_from_me
        || quote_sender_matches_account(
            quote.sender_id.as_deref(),
            quote.sender_phone.as_deref(),
            own_pn,
            own_lid,
        )
}

async fn mentioned_account(ctx: &MessageContext, mentioned: &[String]) -> bool {
    let own_pn = ctx.client.pn();
    let own_lid = ctx.client.lid();
    for jid in mentioned {
        if jid_matches_account(jid, own_pn.as_ref(), own_lid.as_ref()) {
            return true;
        }
        let Ok(parsed) = jid.parse::<Jid>() else {
            continue;
        };
        if parsed.is_lid()
            && let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&parsed).await
            && own_pn
                .as_ref()
                .is_some_and(|own| own.user == entry.phone_number)
        {
            return true;
        }
    }
    false
}

async fn replied_account(
    ctx: &MessageContext,
    history: &MessageHistory,
    quote: Option<&QuotedMessagePayload>,
) -> bool {
    let own_pn = ctx.client.pn();
    let own_lid = ctx.client.lid();
    let quoted_from_me = match quote {
        Some(quote) => history
            .message_by_id(Account::Primary, &quote.message_id, Utc::now())
            .await
            .ok()
            .flatten()
            .is_some_and(|message| message.from_me),
        None => false,
    };
    if group_replied_to_me(
        ctx.info.source.is_from_me,
        ctx.info.source.is_group,
        quote,
        quoted_from_me,
        own_pn.as_ref(),
        own_lid.as_ref(),
    ) {
        return true;
    }
    if ctx.info.source.is_from_me || !ctx.info.source.is_group {
        return false;
    }
    let Some(sender_id) = quote.and_then(|quote| quote.sender_id.as_deref()) else {
        return false;
    };
    let Ok(parsed) = sender_id.parse::<Jid>() else {
        return false;
    };
    if parsed.is_lid()
        && let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&parsed).await
        && phone_matches_own_pn(&entry.phone_number, own_pn.as_ref())
    {
        return true;
    }
    false
}

async fn quoted_context(
    ctx: &MessageContext,
    history: &MessageHistory,
) -> Option<QuotedMessagePayload> {
    let context = message_context_info(&ctx.message)?;
    let message_id = context
        .stanza_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_owned();
    let sender_id = context
        .participant
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let mut text = context.quoted_message.as_option().and_then(message_text);
    let stored = history
        .message_by_id(Account::Primary, &message_id, Utc::now())
        .await
        .ok()
        .flatten();
    if text.is_none() {
        text = stored.as_ref().map(|message| message.text.clone());
    }
    let mut sender_phone = sender_id.as_deref().and_then(phone_from_quoted_jid);
    if sender_phone.is_none()
        && let Some(sender) = sender_id.as_deref()
        && let Ok(jid) = sender.parse::<Jid>()
        && jid.is_lid()
        && let Ok(Some(entry)) = ctx.client.get_lid_pn_entry(&jid).await
    {
        sender_phone = normalize_phone(&entry.phone_number).ok();
    }
    if sender_phone.is_none() {
        sender_phone = stored.as_ref().and_then(|message| {
            if message.from_me {
                None
            } else {
                message.phone.clone()
            }
        });
    }
    Some(QuotedMessagePayload {
        message_id,
        sender_id,
        sender_phone,
        text,
    })
}

fn phone_from_quoted_jid(value: &str) -> Option<String> {
    let jid: Jid = value.parse().ok()?;
    if jid.is_pn() {
        normalize_phone(&jid.user).ok()
    } else {
        None
    }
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
    use tracing::info;
    use whatsapp_rust::prelude::wa::message::ExtendedTextMessage;
    use whatsapp_rust::prelude::{MessageExt, MessageField};

    use super::{
        InboundRoute, QuotedMessagePayload, apply_media, build_inbound_payload, button_reply_text,
        group_replied_to_me, inbound_route, jid_matches_account, mentioned_jids, message_shape,
        message_text, quote_sender_matches_account, quoted_stanza_id, should_divert,
        synthetic_oncall_message, unwrap_inbound_message,
    };
    use crate::whatsapp::client::Jid;

    fn conversation(text: &str) -> whatsapp_rust::prelude::wa::Message {
        whatsapp_rust::prelude::wa::Message {
            conversation: Some(text.to_owned()),
            ..Default::default()
        }
    }

    fn wrap_future_proof(
        field: impl FnOnce(
            whatsapp_rust::prelude::wa::message::FutureProofMessage,
        ) -> whatsapp_rust::prelude::wa::Message,
        inner: whatsapp_rust::prelude::wa::Message,
    ) -> whatsapp_rust::prelude::wa::Message {
        field(whatsapp_rust::prelude::wa::message::FutureProofMessage {
            message: MessageField::some(inner),
        })
    }

    #[test]
    fn only_a_pending_direct_message_leaves_the_on_call_path() {
        assert!(should_divert(false, true));
        assert!(!should_divert(false, false));
        assert!(!should_divert(true, true));
    }

    #[test]
    fn checkin_pending_keeps_direct_replies_off_the_on_call_path() {
        assert_eq!(inbound_route(false, true, false), InboundRoute::Checkin);
        assert_eq!(inbound_route(false, true, true), InboundRoute::Checkin);
        assert_eq!(inbound_route(false, false, true), InboundRoute::Assistant);
        assert_eq!(inbound_route(false, false, false), InboundRoute::OnCall);
        assert_eq!(inbound_route(true, true, true), InboundRoute::OnCall);
    }

    #[test]
    fn captionless_audio_bodies_are_accepted_for_dispatch() {
        // Mirrors the gate in dispatch_inbound / dispatch_if_watched /
        // record_personal_message: any non-blank body is posted, including the
        // bare "[áudio]" fallback when transcription is unavailable.
        fn accept(text: Option<&str>) -> bool {
            text.map(str::trim)
                .filter(|value| !value.is_empty())
                .is_some()
        }
        assert!(accept(Some("[áudio]")));
        assert!(accept(Some("[áudio] preciso de ajuda")));
        assert!(!accept(None));
        assert!(!accept(Some("   ")));
    }

    #[test]
    fn unwrap_finds_audio_inside_associated_child() {
        use whatsapp_rust::prelude::wa::message::AudioMessage;

        let audio = whatsapp_rust::prelude::wa::Message {
            audio_message: MessageField::some(AudioMessage {
                seconds: Some(2),
                ptt: Some(true),
                mimetype: Some("audio/ogg; codecs=opus".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let enveloped = wrap_future_proof(
            |message| whatsapp_rust::prelude::wa::Message {
                associated_child_message: MessageField::some(message),
                ..Default::default()
            },
            audio,
        );
        assert!(unwrap_inbound_message(&enveloped).audio_message.is_set());
        assert!(message_text(&enveloped).is_none());
    }

    #[test]
    fn extracts_plain_conversation_text() {
        assert_eq!(
            message_text(&conversation("todos os chamados já foram sanados")).as_deref(),
            Some("todos os chamados já foram sanados")
        );
    }

    #[test]
    fn extracts_extended_text_with_context_info() {
        let message = whatsapp_rust::prelude::wa::Message {
            extended_text_message: MessageField::some(ExtendedTextMessage {
                text: Some("?".to_owned()),
                context_info: MessageField::some(whatsapp_rust::prelude::wa::ContextInfo {
                    stanza_id: Some("3EB0BUTTON".to_owned()),
                    quoted_message: MessageField::some(conversation("Vou atender")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(message_text(&message).as_deref(), Some("?"));
    }

    #[test]
    fn extracts_free_text_inside_ephemeral_and_associated_child() {
        let inner = conversation("todos os chamados já foram sanados");
        let associated = wrap_future_proof(
            |message| whatsapp_rust::prelude::wa::Message {
                associated_child_message: MessageField::some(message),
                ..Default::default()
            },
            inner,
        );
        let ephemeral = wrap_future_proof(
            |message| whatsapp_rust::prelude::wa::Message {
                ephemeral_message: MessageField::some(message),
                ..Default::default()
            },
            associated,
        );

        // get_base_message peels ephemeral once and stops on associated_child;
        // unwrap_inbound_message keeps going so free text still reaches plantão.
        assert!(
            ephemeral
                .get_base_message()
                .associated_child_message
                .is_set()
        );
        assert_eq!(
            unwrap_inbound_message(&ephemeral).conversation.as_deref(),
            Some("todos os chamados já foram sanados")
        );
        assert_eq!(
            message_text(&ephemeral).as_deref(),
            Some("todos os chamados já foram sanados")
        );
    }

    #[test]
    fn extracts_extended_text_inside_spoiler_wrapper() {
        let inner = whatsapp_rust::prelude::wa::Message {
            extended_text_message: MessageField::some(ExtendedTextMessage {
                text: Some("preciso de ajuda".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let spoiler = wrap_future_proof(
            |message| whatsapp_rust::prelude::wa::Message {
                spoiler_message: MessageField::some(message),
                ..Default::default()
            },
            inner,
        );
        assert_eq!(message_text(&spoiler).as_deref(), Some("preciso de ajuda"));
    }

    #[test]
    fn message_shape_lists_wrapper_fields_without_bodies() {
        let message = wrap_future_proof(
            |inner| whatsapp_rust::prelude::wa::Message {
                associated_child_message: MessageField::some(inner),
                ..Default::default()
            },
            conversation("segredo"),
        );
        assert_eq!(message_shape(&message), "associated_child");
    }

    #[test]
    fn discard_log_records_reason_ids_and_shape() {
        use std::io::{self, Write};
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);

        impl<'a> MakeWriter<'a> for Buffer {
            type Writer = Writer;

            fn make_writer(&'a self) -> Self::Writer {
                Writer(Arc::clone(&self.0))
            }
        }

        struct Writer(Arc<Mutex<Vec<u8>>>);

        impl Write for Writer {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().expect("log buffer").write(buf)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buffer.clone())
            .with_level(true)
            .with_target(false)
            .without_time()
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            info!(
                message_id = "3EB0DROP",
                chat_id = "555194645229@s.whatsapp.net",
                sender_id = "555194645229@s.whatsapp.net",
                reason = "no_extractable_text",
                message_shape = %message_shape(&whatsapp_rust::prelude::wa::Message {
                    associated_child_message: MessageField::some(
                        whatsapp_rust::prelude::wa::message::FutureProofMessage {
                            message: MessageField::none(),
                        },
                    ),
                    ..Default::default()
                }),
                "Inbound message discarded"
            );
        });

        let logged =
            String::from_utf8(buffer.0.lock().expect("log buffer").clone()).expect("utf8 log");
        assert!(logged.contains("Inbound message discarded"), "{logged}");
        assert!(logged.contains("no_extractable_text"), "{logged}");
        assert!(logged.contains("3EB0DROP"), "{logged}");
        assert!(logged.contains("555194645229@s.whatsapp.net"), "{logged}");
        assert!(logged.contains("associated_child"), "{logged}");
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
        assert_eq!(json["mentioned_me"], false);
        assert_eq!(json["mentioned_jids"], serde_json::json!([]));
        assert_eq!(json["replied_to_me"], false);
        assert_eq!(json["quote"], serde_json::Value::Null);
        assert_eq!(json["has_media"], false);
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
                "timestamp": "2026-09-02T11:00:00+00:00",
                "mentioned_me": false,
                "mentioned_jids": [],
                "replied_to_me": false,
                "quote": null,
                "has_media": false,
                "media_type": null,
                "filename": null,
                "mimetype": null,
                "size": null
            })
        );
    }

    #[test]
    fn serializes_group_mentions_and_quoted_context() {
        let payload = super::build_inbound_payload_with_context(
            "3EB0TEST".to_owned(),
            true,
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            Some("5551999999999".to_owned()),
            "Ana".to_owned(),
            "@PnB o servidor caiu".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
            true,
            vec!["5551888888888@s.whatsapp.net".to_owned()],
            Some(QuotedMessagePayload {
                message_id: "3EB0QUOTE".to_owned(),
                sender_id: Some("5551888888888@s.whatsapp.net".to_owned()),
                sender_phone: Some("5551888888888".to_owned()),
                text: Some("alguém viu o alerta?".to_owned()),
            }),
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["mentioned_me"], true);
        assert_eq!(
            json["mentioned_jids"],
            serde_json::json!(["5551888888888@s.whatsapp.net"])
        );
        assert_eq!(json["quote"]["message_id"], "3EB0QUOTE");
        assert_eq!(json["quote"]["text"], "alguém viu o alerta?");
        assert_eq!(json["replied_to_me"], false);
        assert_eq!(json["has_media"], false);
    }

    #[test]
    fn serializes_document_attachment_fields_on_inbound_payload() {
        let mut payload = build_inbound_payload(
            "3EB0DOC".to_owned(),
            true,
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            Some("5551999999999".to_owned()),
            "Ana".to_owned(),
            "[documento: contrato.pdf]".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
        );
        apply_media(
            &mut payload,
            crate::inbound_media::MediaMeta {
                has_media: true,
                media_type: Some("document".to_owned()),
                filename: Some("contrato.pdf".to_owned()),
                mimetype: Some("application/pdf".to_owned()),
                size: Some(2048),
            },
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["has_media"], true);
        assert_eq!(json["media_type"], "document");
        assert_eq!(json["filename"], "contrato.pdf");
        assert_eq!(json["mimetype"], "application/pdf");
        assert_eq!(json["size"], 2048);
        assert_eq!(json["event"], "inbound_message");
        assert_eq!(json["text"], "[documento: contrato.pdf]");
    }

    #[test]
    fn mentioned_jids_come_from_extended_text_context() {
        let message = whatsapp_rust::prelude::wa::Message {
            extended_text_message: MessageField::some(ExtendedTextMessage {
                text: Some("@PnB caiu".to_owned()),
                context_info: MessageField::some(whatsapp_rust::prelude::wa::ContextInfo {
                    mentioned_jid: vec!["5551888888888@s.whatsapp.net".to_owned()],
                    stanza_id: Some("3EB0QUOTE".to_owned()),
                    participant: Some("5551999999999@s.whatsapp.net".to_owned()),
                    quoted_message: MessageField::some(conversation("alerta")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            mentioned_jids(&message),
            vec!["5551888888888@s.whatsapp.net".to_owned()]
        );
        assert_eq!(quoted_stanza_id(&message).as_deref(), Some("3EB0QUOTE"));
        let own = Jid::pn("5551888888888");
        assert!(jid_matches_account(
            "5551888888888@s.whatsapp.net",
            Some(&own),
            None
        ));
        assert!(!jid_matches_account(
            "5551999999999@s.whatsapp.net",
            Some(&own),
            None
        ));
        let lid = Jid::lid("140535792717872");
        assert!(jid_matches_account("140535792717872@lid", None, Some(&lid)));
    }

    fn quote_from(sender_id: Option<&str>, sender_phone: Option<&str>) -> QuotedMessagePayload {
        QuotedMessagePayload {
            message_id: "3EB0QUOTE".to_owned(),
            sender_id: sender_id.map(ToOwned::to_owned),
            sender_phone: sender_phone.map(ToOwned::to_owned),
            text: Some("alerta".to_owned()),
        }
    }

    #[test]
    fn group_reply_matches_the_bot_by_phone_jid() {
        let own_pn = Jid::pn("555126361529");
        let quote = quote_from(Some("555126361529@s.whatsapp.net"), None);
        assert!(quote_sender_matches_account(
            quote.sender_id.as_deref(),
            quote.sender_phone.as_deref(),
            Some(&own_pn),
            None
        ));
        assert!(group_replied_to_me(
            false,
            true,
            Some(&quote),
            false,
            Some(&own_pn),
            None
        ));
    }

    #[test]
    fn group_reply_matches_the_bot_by_phone() {
        let own_pn = Jid::pn("5551926361529");
        let quote = quote_from(None, Some("555126361529"));
        assert!(group_replied_to_me(
            false,
            true,
            Some(&quote),
            false,
            Some(&own_pn),
            None
        ));
    }

    #[test]
    fn group_reply_matches_the_bot_by_lid() {
        let own_lid = Jid::lid("256706739212426");
        let quote = quote_from(Some("256706739212426@lid"), Some("555126361529"));
        assert!(group_replied_to_me(
            false,
            true,
            Some(&quote),
            false,
            None,
            Some(&own_lid)
        ));
        let device_quote = quote_from(Some("256706739212426:12@lid"), None);
        assert!(group_replied_to_me(
            false,
            true,
            Some(&device_quote),
            false,
            None,
            Some(&own_lid)
        ));
    }

    #[test]
    fn group_reply_to_someone_else_does_not_match() {
        let own_pn = Jid::pn("555126361529");
        let own_lid = Jid::lid("256706739212426");
        let quote = quote_from(Some("140535792717872@lid"), Some("5551999999999"));
        assert!(!group_replied_to_me(
            false,
            true,
            Some(&quote),
            false,
            Some(&own_pn),
            Some(&own_lid)
        ));
    }

    #[test]
    fn own_group_reply_never_sets_replied_to_me() {
        let own_pn = Jid::pn("555126361529");
        let own_lid = Jid::lid("256706739212426");
        let quote = quote_from(Some("256706739212426@lid"), Some("555126361529"));
        assert!(!group_replied_to_me(
            true,
            true,
            Some(&quote),
            true,
            Some(&own_pn),
            Some(&own_lid)
        ));
    }

    #[test]
    fn mention_and_reply_together_keep_mentioned_me() {
        let own_pn = Jid::pn("555126361529");
        let quote = quote_from(Some("555126361529@s.whatsapp.net"), Some("555126361529"));
        let mut payload = super::build_inbound_payload_with_context(
            "3EB0TEST".to_owned(),
            true,
            "120363021033254949@g.us".to_owned(),
            "140535792717872:80@lid".to_owned(),
            Some("5551999999999".to_owned()),
            "Ana".to_owned(),
            "@PnB ciente".to_owned(),
            "2026-09-02T11:00:00+00:00".to_owned(),
            true,
            vec!["555126361529@s.whatsapp.net".to_owned()],
            Some(quote.clone()),
        );
        payload.replied_to_me =
            group_replied_to_me(false, true, Some(&quote), false, Some(&own_pn), None);
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["event"], "inbound_message");
        assert_eq!(json["mentioned_me"], true);
        assert_eq!(json["replied_to_me"], true);
        assert_eq!(json["quote"]["sender_id"], "555126361529@s.whatsapp.net");
    }

    #[test]
    fn history_from_me_marks_a_group_reply_when_the_quote_sender_is_missing() {
        let quote = quote_from(None, None);
        assert!(group_replied_to_me(
            false,
            true,
            Some(&quote),
            true,
            None,
            None
        ));
        assert!(!group_replied_to_me(
            false,
            true,
            Some(&quote),
            false,
            None,
            None
        ));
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

    fn quote_context(stanza_id: &str) -> whatsapp_rust::prelude::wa::ContextInfo {
        whatsapp_rust::prelude::wa::ContextInfo {
            stanza_id: Some(stanza_id.to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn quoted_stanza_id_comes_from_reply_types() {
        use whatsapp_rust::prelude::wa::message::{
            ButtonsResponseMessage, InteractiveResponseMessage, TemplateButtonReplyMessage,
        };

        let cases = [
            (
                "3EB0INTERACTIVE",
                whatsapp_rust::prelude::wa::Message {
                    interactive_response_message: MessageField::some(InteractiveResponseMessage {
                        context_info: MessageField::some(quote_context("3EB0INTERACTIVE")),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "3EB0BUTTONS",
                whatsapp_rust::prelude::wa::Message {
                    buttons_response_message: MessageField::some(ButtonsResponseMessage {
                        context_info: MessageField::some(quote_context("3EB0BUTTONS")),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "3EB0TEXT",
                whatsapp_rust::prelude::wa::Message {
                    extended_text_message: MessageField::some(ExtendedTextMessage {
                        text: Some("Ciente".to_owned()),
                        context_info: MessageField::some(quote_context("3EB0TEXT")),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "3EB0TEMPLATE",
                whatsapp_rust::prelude::wa::Message {
                    template_button_reply_message: MessageField::some(TemplateButtonReplyMessage {
                        context_info: MessageField::some(quote_context("3EB0TEMPLATE")),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
        ];

        for (expected, message) in cases {
            assert_eq!(
                quoted_stanza_id(&message).as_deref(),
                Some(expected),
                "{expected}"
            );
        }
    }

    #[test]
    fn template_button_reply_is_read_as_text() {
        use whatsapp_rust::prelude::wa::message::TemplateButtonReplyMessage;

        let reply = whatsapp_rust::prelude::wa::Message {
            template_button_reply_message: MessageField::some(TemplateButtonReplyMessage {
                selected_id: Some("aware".to_owned()),
                selected_display_text: Some("Ciente".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(message_text(&reply).as_deref(), Some("aware"));
    }

    #[test]
    fn quoted_stanza_id_ignores_blank_ids_and_messages_without_a_quote() {
        let blank = whatsapp_rust::prelude::wa::Message {
            extended_text_message: MessageField::some(ExtendedTextMessage {
                text: Some("Ciente".to_owned()),
                context_info: MessageField::some(whatsapp_rust::prelude::wa::ContextInfo {
                    stanza_id: Some("   ".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(quoted_stanza_id(&blank), None);
        assert_eq!(quoted_stanza_id(&conversation("sem citação")), None);
    }

    #[test]
    fn quoted_stanza_id_unwraps_an_ephemeral_button_reply() {
        use whatsapp_rust::prelude::wa::message::InteractiveResponseMessage;

        let inner = whatsapp_rust::prelude::wa::Message {
            interactive_response_message: MessageField::some(InteractiveResponseMessage {
                context_info: MessageField::some(quote_context("3EB0EPHEMERAL")),
                ..Default::default()
            }),
            ..Default::default()
        };
        let wrapped = wrap_future_proof(
            |message| whatsapp_rust::prelude::wa::Message {
                ephemeral_message: MessageField::some(message),
                ..Default::default()
            },
            inner,
        );
        assert_eq!(quoted_stanza_id(&wrapped).as_deref(), Some("3EB0EPHEMERAL"));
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
