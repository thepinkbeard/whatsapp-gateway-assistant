use chrono::{DateTime, Utc};

use crate::{
    AppState,
    api::messages::{MessageDestination, parse_message_destination},
    assistant::{AssistantStore, PersonalMessage, to_chrono},
    error::AppError,
    history::{Account, MessageHistory, NewMessage},
    whatsapp::client::Jid,
};

/// MCP `list_personal_groups` and `GET /whatsapp/personal/groups`. Lists the
/// groups the personal session already participates in, from the live session.
pub async fn perform_list_groups(
    state: &AppState,
    query: Option<&str>,
) -> Result<Vec<crate::whatsapp::service::GroupSummary>, AppError> {
    let personal = state.personal.as_ref().ok_or(AppError::PersonalDisabled)?;
    personal.list_groups(query).await
}

/// MCP `send_personal_message`. Sends on the personal session, records the
/// outbound row, and does not arm the assistant, check-in, or on-call flow.
/// `to` is a phone with country code or a `@g.us` group JID, same routing as
/// `send_image`.
pub async fn perform_send(
    state: &AppState,
    to: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<String, AppError> {
    let personal = state.personal.as_ref().ok_or(AppError::PersonalDisabled)?;
    let store = state.assistant.as_ref().ok_or(AppError::PersonalDisabled)?;
    let settings = state
        .personal_settings
        .as_ref()
        .ok_or(AppError::PersonalDisabled)?;
    if !personal.is_connected() {
        return Err(AppError::PersonalNotConnected);
    }
    let destination = parse_message_destination(to)?;
    if message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    let reply_to = reply_to.map(str::to_owned);
    let (message_id, outbound) = match destination {
        MessageDestination::Phone(phone) => {
            let message_id = personal
                .send_text(phone.clone(), message.to_owned(), reply_to)
                .await?;
            (
                message_id.clone(),
                PersonalOutbound::Phone {
                    phone,
                    message_id,
                    text: message.to_owned(),
                    now: Utc::now(),
                    history_window: settings.history,
                    silence: settings.silence,
                },
            )
        }
        MessageDestination::Group(group_id) => {
            let message_id = personal
                .send_group_text(group_id.clone(), message.to_owned(), reply_to)
                .await?;
            (
                message_id.clone(),
                PersonalOutbound::Group {
                    group_id,
                    message_id,
                    text: message.to_owned(),
                    now: Utc::now(),
                },
            )
        }
    };
    record_personal_outbound(&state.history, store, outbound).await;
    Ok(message_id)
}

enum PersonalOutbound {
    Phone {
        phone: String,
        message_id: String,
        text: String,
        now: DateTime<Utc>,
        history_window: std::time::Duration,
        silence: std::time::Duration,
    },
    Group {
        group_id: String,
        message_id: String,
        text: String,
        now: DateTime<Utc>,
    },
}

/// Persists a personal outbound send so the bot sees `from_me`. Direct
/// replies also land in the assistant store so the silence timer does not
/// fire a false `personal_unanswered`. Group sends stay out of that store:
/// groups never open a personal silence timer.
async fn record_personal_outbound(
    history: &MessageHistory,
    store: &AssistantStore,
    outbound: PersonalOutbound,
) {
    match outbound {
        PersonalOutbound::Phone {
            phone,
            message_id,
            text,
            now,
            history_window,
            silence,
        } => {
            persist_history(
                history,
                NewMessage {
                    account: Account::Personal,
                    message_id: message_id.clone(),
                    chat_id: Jid::pn(phone.clone()).to_string(),
                    phone: Some(phone.clone()),
                    is_group: false,
                    from_me: true,
                    sender_name: None,
                    chat_name: None,
                    kind: "text",
                    text: text.clone(),
                    at: now,
                },
                now,
            )
            .await;
            if let Err(error) = store
                .record(
                    PersonalMessage {
                        chat_id: Jid::pn(phone.clone()).to_string(),
                        phone: Some(phone),
                        sender_name: String::new(),
                        message_id: message_id.clone(),
                        from_me: true,
                        text,
                        at: now,
                    },
                    now,
                    to_chrono(history_window),
                    to_chrono(silence),
                )
                .await
            {
                tracing::warn!(
                    message_id,
                    error = %error,
                    "Personal sent message was not stored in the assistant history"
                );
            }
        }
        PersonalOutbound::Group {
            group_id,
            message_id,
            text,
            now,
        } => {
            persist_history(
                history,
                NewMessage {
                    account: Account::Personal,
                    message_id,
                    chat_id: group_id,
                    phone: None,
                    is_group: true,
                    from_me: true,
                    sender_name: None,
                    chat_name: None,
                    kind: "text",
                    text,
                    at: now,
                },
                now,
            )
            .await;
        }
    }
}

async fn persist_history(history: &MessageHistory, record: NewMessage, now: DateTime<Utc>) {
    let message_id = record.message_id.clone();
    if let Err(error) = history.record(record, now).await {
        tracing::warn!(
            message_id,
            error = %error,
            "Personal sent message was not stored in history"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, TimeZone, Utc};

    use super::{PersonalOutbound, record_personal_outbound};
    use crate::{
        api::messages::{MessageDestination, parse_message_destination},
        assistant::AssistantStore,
        history::{Account, ChatFilter, MessageHistory},
    };

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 28, 12, 0, 0).unwrap()
    }

    #[test]
    fn personal_destination_accepts_phone_and_group_jid() {
        assert_eq!(
            parse_message_destination("+55 (51) 99999-9999").unwrap(),
            MessageDestination::Phone("555199999999".to_owned())
        );
        assert_eq!(
            parse_message_destination("120363021033254949@g.us").unwrap(),
            MessageDestination::Group("120363021033254949@g.us".to_owned())
        );
        assert!(parse_message_destination("5551999999999@s.whatsapp.net").is_err());
        assert!(parse_message_destination("not-a-phone").is_err());
    }

    #[tokio::test]
    async fn outbound_personal_send_is_stored_as_from_me_and_cancels_silence() {
        let history = MessageHistory::in_memory();
        let path = std::env::temp_dir().join(format!(
            "whatsapp-personal-send-{}-{}.json",
            std::process::id(),
            now().timestamp()
        ));
        let store = AssistantStore::load(path.clone()).expect("store");
        let at = now();
        store
            .record(
                crate::assistant::PersonalMessage {
                    chat_id: "555188888888@s.whatsapp.net".to_owned(),
                    phone: Some("555188888888".to_owned()),
                    sender_name: "Ana".to_owned(),
                    message_id: "IN1".to_owned(),
                    from_me: false,
                    text: "consegue falar agora?".to_owned(),
                    at,
                },
                at,
                ChronoDuration::hours(24),
                ChronoDuration::minutes(15),
            )
            .await
            .expect("inbound");

        record_personal_outbound(
            &history,
            &store,
            PersonalOutbound::Phone {
                phone: "555188888888".to_owned(),
                message_id: "OUT1".to_owned(),
                text: "já te respondo".to_owned(),
                now: at + ChronoDuration::minutes(1),
                history_window: Duration::from_secs(24 * 60 * 60),
                silence: Duration::from_secs(15 * 60),
            },
        )
        .await;

        let messages = history
            .recent(
                ChatFilter::Phone("555188888888".into()),
                Some(Account::Personal),
                10,
                at + ChronoDuration::minutes(1),
            )
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].account, Account::Personal);
        assert!(messages[0].from_me);
        assert_eq!(messages[0].message_id, "OUT1");
        assert_eq!(messages[0].text, "já te respondo");

        let primary = history
            .recent(
                ChatFilter::Phone("555188888888".into()),
                Some(Account::Primary),
                10,
                at + ChronoDuration::minutes(1),
            )
            .await
            .unwrap();
        assert!(primary.is_empty());

        assert!(
            store
                .take_due(at + ChronoDuration::minutes(20), ChronoDuration::hours(24))
                .await
                .expect("due")
                .is_empty()
        );
        assert!(
            !store
                .is_pending("555188888888", at + ChronoDuration::minutes(1))
                .await
                .expect("pending")
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn outbound_personal_group_send_is_stored_as_from_me_without_arming() {
        let history = MessageHistory::in_memory();
        let path = std::env::temp_dir().join(format!(
            "whatsapp-personal-group-send-{}-{}.json",
            std::process::id(),
            now().timestamp()
        ));
        let store = AssistantStore::load(path.clone()).expect("store");
        let at = now();
        let group_id = "120363021033254949@g.us";

        record_personal_outbound(
            &history,
            &store,
            PersonalOutbound::Group {
                group_id: group_id.to_owned(),
                message_id: "GOUT1".to_owned(),
                text: "aviso no grupo".to_owned(),
                now: at,
            },
        )
        .await;

        let messages = history
            .recent(
                ChatFilter::ChatId(group_id.to_owned()),
                Some(Account::Personal),
                10,
                at,
            )
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].account, Account::Personal);
        assert!(messages[0].from_me);
        assert!(messages[0].is_group);
        assert_eq!(messages[0].chat_id, group_id);
        assert_eq!(messages[0].message_id, "GOUT1");
        assert_eq!(messages[0].text, "aviso no grupo");

        let primary = history
            .recent(
                ChatFilter::ChatId(group_id.to_owned()),
                Some(Account::Primary),
                10,
                at,
            )
            .await
            .unwrap();
        assert!(primary.is_empty());

        assert!(
            store
                .history_for_phone("555188888888", at, ChronoDuration::hours(24))
                .await
                .expect("history")
                .is_empty()
        );
        assert!(!store.is_pending("555188888888", at).await.expect("pending"));
        let _ = std::fs::remove_file(path);
    }
}
