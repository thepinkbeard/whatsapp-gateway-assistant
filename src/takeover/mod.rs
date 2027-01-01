mod store;

use std::{collections::HashSet, sync::Arc, time::Duration as StdDuration};

use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use chrono_tz::America::Sao_Paulo;
use reqwest::Client;
use tracing::{info, warn};
use whatsapp_rust::prelude::MessageContext;

use crate::{
    config::{InboundWebhook, TakeoverSettings},
    history::{counterpart_phone, describe},
    observer::{InboundMessagePayload, dispatch_inbound_webhook},
    whatsapp::service::normalize_phone,
};

pub use store::{HumanModeChat, TakeoverStore, store_path};

/// Clinic owner. Always exempt, even if the env list is empty or omits it.
pub const CLINIC_OWNER_PHONE: &str = "555182456663";

#[derive(Clone)]
pub struct TakeoverGate {
    pub store: Arc<TakeoverStore>,
    pub settings: TakeoverSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncomingAction {
    Forward,
    Hold,
    ReleaseAfterHours,
}

pub fn is_business_hours(now: DateTime<Utc>) -> bool {
    let local = now.with_timezone(&Sao_Paulo);
    matches!(
        local.weekday(),
        Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu | Weekday::Fri
    ) && (8..18).contains(&local.hour())
}

pub fn is_exempt(phone: &str, exempt: &HashSet<String>) -> bool {
    match normalize_phone(phone) {
        Ok(normalized) => exempt.contains(&normalized),
        Err(_) => exempt.contains(phone.trim()),
    }
}

/// A 1:1 `from_me` message is human when this process did not send it.
///
/// The gateway records every id it submits through the API/MCP. The companion
/// also sees its own sends echoed back (`is_from_me` with this device's id).
/// Phone traffic uses device 0; WhatsApp Web uses another companion id.
pub fn is_human_outgoing(
    from_me: bool,
    is_group: bool,
    gateway_send: bool,
    sender_device: u16,
    own_devices: &[u16],
) -> bool {
    if !from_me || is_group || gateway_send {
        return false;
    }
    if sender_device != 0 && own_devices.contains(&sender_device) {
        return false;
    }
    true
}

pub fn incoming_action(
    is_group: bool,
    exempt: bool,
    human_mode: bool,
    now: DateTime<Utc>,
) -> IncomingAction {
    if is_group || exempt || !human_mode {
        IncomingAction::Forward
    } else if is_business_hours(now) {
        IncomingAction::Hold
    } else {
        IncomingAction::ReleaseAfterHours
    }
}

pub fn own_companion_devices(ctx: &MessageContext) -> Vec<u16> {
    let mut devices = Vec::new();
    if let Some(pn) = ctx.client.pn() {
        devices.push(pn.device);
    }
    if let Some(lid) = ctx.client.lid() {
        devices.push(lid.device);
    }
    devices
}

impl TakeoverGate {
    pub async fn observe_outgoing(&self, ctx: &MessageContext) {
        if !ctx.info.source.is_from_me || ctx.info.source.is_group {
            return;
        }
        if describe(&ctx.message).is_none() {
            return;
        }
        let Some(phone) = counterpart_phone(ctx).await else {
            return;
        };
        let Ok(phone) = normalize_phone(&phone) else {
            return;
        };
        if is_exempt(&phone, &self.settings.exempt_phones) {
            return;
        }
        let now = Utc::now();
        let gateway_send = self.store.is_gateway_send(&ctx.info.id, now).await;
        let human = is_human_outgoing(
            true,
            false,
            gateway_send,
            ctx.info.source.sender.device,
            &own_companion_devices(ctx),
        );
        if human {
            if let Err(error) = self
                .store
                .enter_human_mode(&phone, ctx.info.timestamp)
                .await
            {
                warn!(error = %error, phone = %phone, "Failed to enter human takeover mode");
            } else {
                info!(phone = %phone, message_id = %ctx.info.id, "Chat entered human takeover mode");
            }
            return;
        }
        if let Err(error) = self.store.note_outgoing(&phone).await {
            warn!(error = %error, phone = %phone, "Failed to mark human-mode chat as answered");
        }
    }

    pub async fn decide_inbound(
        &self,
        payload: &InboundMessagePayload,
        now: DateTime<Utc>,
    ) -> IncomingAction {
        if payload.is_group {
            return IncomingAction::Forward;
        }
        let Some(phone) = payload.sender_phone.as_deref() else {
            return IncomingAction::Forward;
        };
        let Ok(phone) = normalize_phone(phone) else {
            return IncomingAction::Forward;
        };
        incoming_action(
            false,
            is_exempt(&phone, &self.settings.exempt_phones),
            self.store.is_human_mode(&phone).await,
            now,
        )
    }

    pub async fn hold(&self, payload: InboundMessagePayload, now: DateTime<Utc>) {
        let Some(phone) = payload.sender_phone.as_deref() else {
            return;
        };
        let Ok(phone) = normalize_phone(phone) else {
            return;
        };
        if let Err(error) = self.store.hold_inbound(&phone, payload, now).await {
            warn!(error = %error, phone = %phone, "Failed to hold inbound message during human takeover");
        } else {
            info!(phone = %phone, "Inbound message held while a human handles the chat");
        }
    }

    pub async fn release_after_hours(&self, phone: &str) -> Vec<InboundMessagePayload> {
        match self.store.clear_human_mode(phone).await {
            Ok(held) => {
                info!(phone = %phone, held = held.len(), "Human takeover cleared outside business hours");
                held
            }
            Err(error) => {
                warn!(error = %error, phone = %phone, "Failed to clear human takeover");
                Vec::new()
            }
        }
    }
}

pub async fn run_timeout_loop(gate: TakeoverGate, http: Client, webhook: InboundWebhook) {
    let mut ticker = tokio::time::interval(StdDuration::from_secs(5));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        match gate
            .store
            .take_timed_out(
                Utc::now(),
                chrono::Duration::from_std(gate.settings.timeout)
                    .unwrap_or_else(|_| chrono::Duration::minutes(30)),
            )
            .await
        {
            Ok(due) => {
                for (phone, messages) in due {
                    info!(
                        phone = %phone,
                        count = messages.len(),
                        "Human takeover timed out; forwarding held messages to the assistant"
                    );
                    for payload in messages {
                        dispatch_inbound_webhook(http.clone(), webhook.clone(), payload);
                    }
                }
            }
            Err(error) => warn!(error = %error, "Human takeover timeout check failed"),
        }
    }
}

pub fn default_exempt_phones() -> HashSet<String> {
    let mut phones = HashSet::new();
    if let Ok(owner) = normalize_phone(CLINIC_OWNER_PHONE) {
        phones.insert(owner);
    }
    phones
}

pub fn parse_exempt_phones(value: Option<&str>) -> Result<HashSet<String>, &'static str> {
    let mut phones = default_exempt_phones();
    let Some(raw) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(phones);
    };
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let phone = normalize_phone(part)
            .map_err(|_| "HUMAN_TAKEOVER_EXEMPT_PHONES has an invalid phone")?;
        phones.insert(phone);
    }
    Ok(phones)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sao_paulo(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
        Sao_Paulo
            .with_ymd_and_hms(year, month, day, hour, min, sec)
            .single()
            .expect("local time")
            .with_timezone(&Utc)
    }

    #[test]
    fn business_hours_cover_weekday_morning_through_1759() {
        // Friday 1 Jan 2027.
        assert!(!is_business_hours(sao_paulo(2027, 1, 1, 7, 59, 59)));
        assert!(is_business_hours(sao_paulo(2027, 1, 1, 8, 0, 0)));
        assert!(is_business_hours(sao_paulo(2027, 1, 1, 12, 0, 0)));
        assert!(is_business_hours(sao_paulo(2027, 1, 1, 17, 59, 59)));
        assert!(!is_business_hours(sao_paulo(2027, 1, 1, 18, 0, 0)));
        assert!(!is_business_hours(sao_paulo(2027, 1, 1, 23, 0, 0)));
    }

    #[test]
    fn weekend_is_outside_business_hours_all_day() {
        // Saturday 2 Jan 2027 and Sunday 3 Jan 2027.
        assert!(!is_business_hours(sao_paulo(2027, 1, 2, 10, 0, 0)));
        assert!(!is_business_hours(sao_paulo(2027, 1, 3, 15, 30, 0)));
        // Monday 4 Jan 2027 is back on the weekday window.
        assert!(is_business_hours(sao_paulo(2027, 1, 4, 8, 0, 0)));
    }

    #[test]
    fn gateway_echo_is_not_human_and_phone_or_web_is() {
        assert!(!is_human_outgoing(true, false, true, 12, &[12]));
        assert!(!is_human_outgoing(true, false, false, 12, &[12]));
        assert!(is_human_outgoing(true, false, false, 0, &[12]));
        assert!(is_human_outgoing(true, false, false, 7, &[12]));
        assert!(!is_human_outgoing(true, true, false, 0, &[12]));
        assert!(!is_human_outgoing(false, false, false, 0, &[12]));
    }

    #[test]
    fn exempt_owner_number_is_always_present() {
        let phones = parse_exempt_phones(None).unwrap();
        assert!(is_exempt("555182456663", &phones));
        assert!(is_exempt("+55 51 82456-663", &phones));
        let extra = parse_exempt_phones(Some("5551999999999, 555182456663")).unwrap();
        assert!(is_exempt("5551999999999", &extra));
        assert!(is_exempt("555182456663", &extra));
    }

    #[test]
    fn human_mode_holds_only_during_business_hours() {
        let weekday_noon = sao_paulo(2027, 1, 1, 12, 0, 0);
        let weekday_night = sao_paulo(2027, 1, 1, 18, 0, 0);
        let saturday = sao_paulo(2027, 1, 2, 12, 0, 0);
        assert_eq!(
            incoming_action(false, false, true, weekday_noon),
            IncomingAction::Hold
        );
        assert_eq!(
            incoming_action(false, false, true, weekday_night),
            IncomingAction::ReleaseAfterHours
        );
        assert_eq!(
            incoming_action(false, false, true, saturday),
            IncomingAction::ReleaseAfterHours
        );
        assert_eq!(
            incoming_action(false, true, true, weekday_noon),
            IncomingAction::Forward
        );
        assert_eq!(
            incoming_action(true, false, true, weekday_noon),
            IncomingAction::Forward
        );
        assert_eq!(
            incoming_action(false, false, false, weekday_noon),
            IncomingAction::Forward
        );
    }
}
