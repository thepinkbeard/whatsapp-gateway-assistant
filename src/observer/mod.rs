pub(crate) mod inbound;
mod store;
mod validate;
mod webhook;

#[cfg(test)]
pub use inbound::build_inbound_payload;
pub(crate) use inbound::quoted_stanza_id;
pub use inbound::{
    InboundMessagePayload, dispatch_inbound, dispatch_inbound_webhook, message_text,
    synthetic_oncall_message, unwrap_inbound_message,
};
pub use store::{Observer, ObserverStore, mask_bearer_token, observer_store_path};
pub use validate::{
    inbound_text, matches_group_query, parse_group_id, validate_bearer_token, validate_webhook_url,
};
pub(crate) use webhook::resolve_sender_phone;
pub use webhook::{dispatch_if_watched, phone_from_jids};

use std::sync::Arc;

use reqwest::Client;

/// Shared HTTP client used to POST inbound group messages to registered endpoints.
pub fn webhook_http_client() -> reqwest::Result<Client> {
    Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
}

pub type SharedObserverStore = Arc<ObserverStore>;
