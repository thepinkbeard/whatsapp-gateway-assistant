use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ErrorData as McpError, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde::Serialize;

use crate::error::AppError;
use crate::store::parse_since;
use crate::whatsapp::service::WhatsAppService;

#[derive(Clone)]
pub struct WhatsAppMcp {
    whatsapp: Arc<WhatsAppService>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct QueryParams {
    /// Nome, telefone ou fragmento do JID da conversa.
    query: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RecentChatsParams {
    /// Início do período: YYYY-MM-DD ou RFC3339. Padrão: hoje à meia-noite em America/Sao_Paulo.
    since: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ChatMessagesParams {
    /// JID da conversa (ex.: 5551999999999@s.whatsapp.net ou 1203...@g.us).
    chat_id: String,
    /// Início do período: YYYY-MM-DD ou RFC3339. Se omitido, devolve as mais recentes no índice.
    since: Option<String>,
    /// Máximo de mensagens (padrão 50, máximo 100).
    limit: Option<u32>,
    /// Se true, pede mensagens mais antigas ao celular (PDO) quando houver âncora no índice.
    older: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UnansweredParams {
    /// Início do período: YYYY-MM-DD ou RFC3339. Padrão: hoje à meia-noite em America/Sao_Paulo.
    since: Option<String>,
    /// Inclui grupos. Padrão: false (só DMs).
    include_groups: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SendTextParams {
    /// Telefone com DDI (ex.: 5551999999999) ou JID completo (DM ou grupo).
    to: String,
    /// Texto a enviar.
    message: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReplyTextParams {
    /// JID da conversa.
    chat_id: String,
    /// ID da mensagem que deve ser citada.
    message_id: String,
    /// Texto da resposta.
    message: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct GroupsParams {
    /// Filtro opcional pelo nome do grupo.
    query: Option<String>,
}

fn json_result<T: Serialize>(result: Result<T, AppError>) -> Result<CallToolResult, McpError> {
    match result {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value)
                .unwrap_or_else(|error| format!("failed to serialize: {error}"));
            Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
        }
        Err(error) => Ok(CallToolResult::error(vec![ContentBlock::text(
            error.to_string(),
        )])),
    }
}

fn clamp_limit(limit: Option<u32>) -> usize {
    limit.unwrap_or(50).clamp(1, 100) as usize
}

#[tool_router]
impl WhatsAppMcp {
    pub fn new(whatsapp: Arc<WhatsAppService>) -> Self {
        Self { whatsapp }
    }

    #[tool(description = "Indica se a sessão WhatsApp Web deste gateway está conectada.")]
    async fn whatsapp_status(&self) -> Result<CallToolResult, McpError> {
        json_result(Ok(serde_json::json!({
            "connected": self.whatsapp.is_connected(),
        })))
    }

    #[tool(description = "Lista os grupos em que esta sessão participa. Filtro opcional por nome.")]
    async fn list_groups(
        &self,
        Parameters(params): Parameters<GroupsParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            self.whatsapp
                .list_groups(params.query.as_deref())
                .await
                .map(|groups| serde_json::json!({ "groups": groups })),
        )
    }

    #[tool(
        description = "Busca conversas por nome, telefone ou JID no índice em memória e nos grupos da sessão. Use antes de send_text quando o destinatário for um nome."
    )]
    async fn find_chats(
        &self,
        Parameters(params): Parameters<QueryParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            self.whatsapp
                .find_chats(&params.query)
                .await
                .map(|chats| serde_json::json!({ "chats": chats })),
        )
    }

    #[tool(
        description = "Lista conversas com atividade no período. O índice é em RAM: após restart só há dados se o celular mandar HistorySync ou se novas mensagens chegarem."
    )]
    async fn list_recent_chats(
        &self,
        Parameters(params): Parameters<RecentChatsParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            async {
                let since = parse_since(params.since.as_deref())?;
                Ok(serde_json::json!({
                    "since": since.to_rfc3339(),
                    "chats": self.whatsapp.recent_chats(since).await,
                }))
            }
            .await,
        )
    }

    #[tool(
        description = "Devolve o corpo recente de uma conversa a partir do índice em memória. Se older=true, pede histórico extra ao celular quando houver âncora."
    )]
    async fn get_chat_messages(
        &self,
        Parameters(params): Parameters<ChatMessagesParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            self.whatsapp
                .chat_messages(
                    &params.chat_id,
                    params.since.as_deref(),
                    clamp_limit(params.limit),
                    params.older.unwrap_or(false),
                )
                .await,
        )
    }

    #[tool(
        description = "Lista conversas cuja última mensagem no período não é sua. Isso não julga se ficou um ponto em aberto: leia get_chat_messages em seguida. Por padrão só DMs."
    )]
    async fn unanswered_chats(
        &self,
        Parameters(params): Parameters<UnansweredParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            async {
                let since = parse_since(params.since.as_deref())?;
                Ok(serde_json::json!({
                    "since": since.to_rfc3339(),
                    "chats": self.whatsapp
                        .unanswered_chats(since, params.include_groups.unwrap_or(false))
                        .await,
                }))
            }
            .await,
        )
    }

    #[tool(
        description = "Envia texto para um telefone (DDI, só dígitos) ou JID de DM/grupo. Se o destinatário for um nome, use find_chats primeiro e desambiguie."
    )]
    async fn send_text(
        &self,
        Parameters(params): Parameters<SendTextParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            self.whatsapp
                .send_text_to(&params.to, params.message)
                .await
                .map(|message_id| serde_json::json!({ "success": true, "message_id": message_id })),
        )
    }

    #[tool(
        description = "Responde citando uma mensagem já vista no índice (chat_id + message_id)."
    )]
    async fn reply_text(
        &self,
        Parameters(params): Parameters<ReplyTextParams>,
    ) -> Result<CallToolResult, McpError> {
        json_result(
            self.whatsapp
                .reply_text(&params.chat_id, &params.message_id, params.message)
                .await
                .map(|message_id| serde_json::json!({ "success": true, "message_id": message_id })),
        )
    }
}

#[tool_handler(
    name = "whatsapp-gateway",
    version = "0.1.0",
    instructions = "Gateway WhatsApp Web. O histórico fica só em RAM (mensagens ao vivo, envios deste processo e HistorySync quando o celular mandar). Use find_chats para resolver nomes antes de send_text. Para 'o que ficou em aberto hoje': unanswered_chats e depois get_chat_messages — o julgamento do texto é seu, não da heurística. Desambiguie quando find_chats devolver mais de um resultado. Não invente JIDs."
)]
impl ServerHandler for WhatsAppMcp {}
