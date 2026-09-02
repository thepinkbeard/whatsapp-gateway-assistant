use whatsapp_rust::prelude::Jid;
use whatsapp_rust::wacore_binary::JidExt;

use crate::error::AppError;

pub fn parse_group_id(value: &str) -> Result<String, AppError> {
    let jid: Jid = value
        .trim()
        .parse()
        .map_err(|_| AppError::InvalidRequest("Invalid group id"))?;
    if !jid.is_group() {
        return Err(AppError::InvalidRequest("Invalid group id"));
    }
    Ok(jid.to_string())
}

pub fn validate_webhook_url(url: &str) -> Result<(), AppError> {
    let parsed = reqwest::Url::parse(url.trim())
        .map_err(|_| AppError::InvalidRequest("Invalid webhook URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(AppError::InvalidRequest(
            "Webhook URL must be http or https",
        ));
    }
    if parsed.host_str().is_none() {
        return Err(AppError::InvalidRequest("Invalid webhook URL"));
    }
    Ok(())
}

pub fn validate_bearer_token(token: &str) -> Result<(), AppError> {
    if token.trim().is_empty() {
        return Err(AppError::InvalidRequest("Bearer token must not be empty"));
    }
    Ok(())
}

pub fn matches_group_query(name: &str, query: Option<&str>) -> bool {
    let Some(query) = query.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    name.to_lowercase().contains(&query.to_lowercase())
}

pub fn inbound_text<'a>(text: Option<&'a str>, caption: Option<&'a str>) -> Option<&'a str> {
    text.map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| caption.map(str::trim).filter(|value| !value.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::{
        inbound_text, matches_group_query, parse_group_id, validate_bearer_token,
        validate_webhook_url,
    };

    #[test]
    fn accepts_group_jids_and_rejects_personal_chats() {
        assert!(matches!(
            parse_group_id("120363021033254949@g.us").as_deref(),
            Ok("120363021033254949@g.us")
        ));
        assert!(parse_group_id("5551999999999@s.whatsapp.net").is_err());
        assert!(parse_group_id("not-a-jid").is_err());
        assert!(parse_group_id("").is_err());
    }

    #[test]
    fn accepts_http_webhook_urls_only() {
        assert!(validate_webhook_url("https://example.com/hooks/whatsapp").is_ok());
        assert!(validate_webhook_url("http://localhost:3000/hook").is_ok());
        assert!(validate_webhook_url("ftp://example.com/hook").is_err());
        assert!(validate_webhook_url("not a url").is_err());
        assert!(validate_webhook_url("https://").is_err());
    }

    #[test]
    fn rejects_blank_bearer_tokens() {
        assert!(validate_bearer_token("secret").is_ok());
        assert!(validate_bearer_token("   ").is_err());
        assert!(validate_bearer_token("").is_err());
    }

    #[test]
    fn filters_group_names_case_insensitively() {
        assert!(matches_group_query("Equipe Fiscal", None));
        assert!(matches_group_query("Equipe Fiscal", Some("")));
        assert!(matches_group_query("Equipe Fiscal", Some("fiscal")));
        assert!(matches_group_query("Equipe Fiscal", Some("EQUIPE")));
        assert!(!matches_group_query("Equipe Fiscal", Some("vendas")));
    }

    #[test]
    fn prefers_conversation_text_then_caption() {
        assert_eq!(inbound_text(Some("olá"), Some("caption")), Some("olá"));
        assert_eq!(inbound_text(Some("   "), Some("foto")), Some("foto"));
        assert_eq!(inbound_text(None, Some("foto")), Some("foto"));
        assert_eq!(inbound_text(Some("  "), Some("  ")), None);
        assert_eq!(inbound_text(None, None), None);
    }
}
