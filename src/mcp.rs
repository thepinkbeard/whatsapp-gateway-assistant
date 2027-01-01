use rmcp::{
    ErrorData as McpError,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    schemars::JsonSchema,
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    AppState,
    api::{assistant, checkin, history, messages, personal, takeover},
};

#[derive(Clone)]
pub struct GatewayMcp {
    state: AppState,
}

impl GatewayMcp {
    pub fn service(
        state: AppState,
        allowed_hosts: Vec<String>,
    ) -> StreamableHttpService<Self, LocalSessionManager> {
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(crate::media::DOCUMENT_MAX_BODY_BYTES);
        let mut config = config;
        config.allowed_hosts = allowed_hosts;
        StreamableHttpService::new(
            move || {
                Ok(Self {
                    state: state.clone(),
                })
            },
            LocalSessionManager::default().into(),
            config,
        )
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendMessageParams {
    /// Telefone com DDI. Só os dígitos importam.
    to: String,
    /// Texto enviado em conversa direta pela sessão principal do WhatsApp.
    message: String,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendAssistantParams {
    /// Telefone com DDI. Só os dígitos importam.
    to: String,
    /// Texto enviado pelo WhatsApp da Preto no Branco.
    message: String,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EscalateParams {
    /// Telefone que está em espera depois de send_assistant_message.
    to: String,
    /// Pedido da pessoa, nas palavras dela. O plantão recebe isso como mensagem de entrada.
    text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CloseParams {
    /// Telefone que deixa de ser desviado do plantão.
    to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecentParams {
    /// Telefone com DDI para conversa direta, ou o chat_id de um grupo (termina em @g.us).
    chat: String,
    /// primary (WhatsApp da Preto no Branco), personal (WhatsApp particular) ou all. Vazio: all.
    #[serde(default)]
    account: Option<String>,
    /// Quantas mensagens trazer, das mais recentes. Padrão 30, máximo 200.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecentChatsParams {
    /// primary (WhatsApp da Preto no Branco), personal (WhatsApp particular) ou all. Vazio: all.
    #[serde(default)]
    account: Option<String>,
    /// Filtro opcional pelo nome da conversa (case e acento indiferentes). Ex.: "Preto no Branco".
    #[serde(default)]
    query: Option<String>,
    /// Quantas conversas trazer, das mais recentes. Padrão 30, máximo 200.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListPersonalGroupsParams {
    /// Filtro opcional pelo nome do grupo (case e acento indiferentes). Ex.: "Equipe PnB".
    #[serde(default)]
    query: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendImageParams {
    /// Telefone com DDI, ou JID de grupo terminado em @g.us. No telefone, só os dígitos importam.
    to: String,
    /// URL HTTPS da imagem em um host de MEDIA_ALLOWED_HOSTS. Baixada na hora do envio.
    url: String,
    /// Legenda opcional da imagem.
    #[serde(default)]
    caption: Option<String>,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendDocumentParams {
    /// Telefone com DDI, ou JID de grupo terminado em @g.us. No telefone, só os dígitos importam.
    to: String,
    /// Conteúdo do arquivo em base64, puro ou com prefixo data:<mime>;base64,. Informe este campo ou url.
    #[serde(default)]
    data_base64: Option<String>,
    /// URL HTTPS do documento em um host de MEDIA_ALLOWED_HOSTS. Informe este campo ou data_base64.
    #[serde(default)]
    url: Option<String>,
    /// Nome do arquivo mostrado no WhatsApp, por exemplo contrato.pdf.
    #[serde(default)]
    filename: Option<String>,
    /// Legenda opcional do documento.
    #[serde(default)]
    caption: Option<String>,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
    /// MIME type explícito, por exemplo application/pdf. Sem ele o gateway infere pelo conteúdo ou pelo nome.
    #[serde(default)]
    mimetype: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendContactParams {
    /// Telefone com DDI de quem recebe o cartão. Só os dígitos importam.
    to: String,
    /// Nome exibido no cartão.
    name: String,
    /// Telefone com DDI do contato no cartão. Só os dígitos importam.
    phone: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendGroupParams {
    /// chat_id do grupo, termina em @g.us.
    chat_id: String,
    /// Texto enviado no grupo pelo WhatsApp da Preto no Branco.
    message: String,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendPersonalParams {
    /// Telefone com DDI, ou JID de grupo terminado em @g.us. No telefone, só os dígitos importam.
    to: String,
    /// Texto enviado pelo WhatsApp pessoal do Leonardo.
    message: String,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SendCheckinParams {
    /// Telefone com DDI. Só os dígitos importam.
    to: String,
    /// Texto enviado pelo WhatsApp da Preto no Branco.
    message: String,
    /// Id da mensagem recebida que esta resposta cita. Vazio: envia sem citação.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CloseCheckinParams {
    /// Telefone que deixa de desviar as respostas para o webhook de check-in.
    to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DownloadMediaParams {
    /// Id da mensagem recebida na sessão da Preto no Branco.
    message_id: String,
    /// Telefone com DDI, ou chat_id de grupo (@g.us). Opcional; confere se a mensagem é desse chat.
    #[serde(default)]
    chat: Option<String>,
    /// Só primary. Vazio: primary. personal não baixa mídia.
    #[serde(default)]
    account: Option<String>,
}

#[tool_router]
impl GatewayMcp {
    #[tool(
        description = "Lista conversas diretas em atendimento humano. Somente leitura. Cada item traz phone, human_since, held_count (mensagens do paciente ainda sem resposta, retidas no horário comercial) e oldest_held_at. Enquanto o chat está nessa lista e é dia útil das 08:00 às 17:59 em America/Sao_Paulo, a mensagem do paciente não vai ao webhook do assistente. Fora desse horário, ou depois de 30 minutos sem resposta humana, o gateway libera o chat e encaminha de novo."
    )]
    async fn list_human_mode_chats(&self) -> Result<CallToolResult, McpError> {
        json_ok(&json!({ "chats": takeover::list_human_mode_chats(&self.state).await }))
    }

    #[tool(
        description = "Lista conversas (diretas e grupos) com tráfego na janela de HISTORY_RETENTION_HOURS (padrão 24 horas), da mais recente para a mais antiga. Use quando precisar descobrir o id de um grupo (termina em @g.us) ou o telefone de um contato pelo nome. query filtra o nome (case e acento indiferentes). Cada item traz id para passar em get_recent_messages: telefone na conversa direta, chat_id @g.us no grupo. name pode ser null se o gateway ainda não viu o assunto do grupo ou o push name do contato. Só aparece quem teve mensagem nessa janela. Na sessão pessoal, grupos sem envio gravado nessa janela não aparecem; para listar os grupos em que o WhatsApp pessoal participa, use list_personal_groups."
    )]
    async fn list_recent_chats(
        &self,
        Parameters(params): Parameters<RecentChatsParams>,
    ) -> Result<CallToolResult, McpError> {
        match history::perform_recent_chats(
            &self.state,
            params.account.as_deref(),
            params.query.as_deref(),
            params.limit,
        )
        .await
        {
            Ok(chats) => json_ok(&json!({ "chats": chats })),
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Lista os grupos em que o WhatsApp pessoal do Leonardo participa, consultando a própria sessão. Inclui grupos já presentes, mesmo sem mensagem na janela de HISTORY_RETENTION_HOURS (padrão 24 horas). query filtra o nome (case e acento indiferentes). Cada item traz id (chat_id terminado em @g.us), name (assunto do grupo) e size. Use esse chat_id em send_personal_message e get_recent_messages. Sem a sessão pessoal habilitada responde que ela não está habilitada; desconectada, que não está conectada."
    )]
    async fn list_personal_groups(
        &self,
        Parameters(params): Parameters<ListPersonalGroupsParams>,
    ) -> Result<CallToolResult, McpError> {
        match personal::perform_list_groups(&self.state, params.query.as_deref()).await {
            Ok(groups) => json_ok(&json!({ "groups": groups })),
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Lê as últimas mensagens de uma conversa, na janela de HISTORY_RETENTION_HOURS (padrão 24 horas), da mais antiga para a mais nova. chat é o telefone com DDI (conversa direta) ou o chat_id de um grupo (@g.us). Para descobrir o id de um grupo pelo nome, chame list_recent_chats (Preto no Branco) ou list_personal_groups (WhatsApp pessoal). Traz os dois lados: from_me true é a própria conta (o Leonardo no particular, a Preto no Branco na primary, inclusive o que você enviou). account diz de qual WhatsApp veio cada mensagem. Mídia sem legenda aparece como [áudio], [imagem] etc. Cada item traz has_media, media_type, filename, mimetype e size quando a mensagem recebida na primary tem anexo. Use antes de responder para ter o contexto inteiro, não só a última mensagem. Para baixar o arquivo, chame download_media com o message_id."
    )]
    async fn get_recent_messages(
        &self,
        Parameters(params): Parameters<RecentParams>,
    ) -> Result<CallToolResult, McpError> {
        match history::perform_recent(
            &self.state,
            &params.chat,
            params.account.as_deref(),
            params.limit,
        )
        .await
        {
            Ok(messages) => json_ok(&json!({ "chat": params.chat, "messages": messages })),
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia texto em conversa direta pela sessão principal do WhatsApp. to é o telefone com DDI; só os dígitos importam. reply_to cita uma mensagem recente desse chat quando o id ainda está em memória. Não exige sessão pessoal nem webhook de check-in, e não arma espera."
    )]
    async fn send_message(
        &self,
        Parameters(params): Parameters<SendMessageParams>,
    ) -> Result<CallToolResult, McpError> {
        match messages::perform_send_text(
            &self.state,
            &params.to,
            &params.message,
            params.reply_to.as_deref(),
        )
        .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Baixa e descriptografa a mídia recebida no WhatsApp da Preto no Branco (grupo @g.us ou conversa direta). message_id é o id da mensagem. chat é opcional (telefone ou @g.us) e confere o chat. account, se vier, precisa ser primary. Devolve data_base64, filename, mimetype, size e media_type. Limite: 20 MB decodificados. Só mensagens ainda na janela de HISTORY_RETENTION_HOURS (padrão 24 horas); o arquivo no CDN do WhatsApp pode expirar antes. Não envia nada pelo WhatsApp."
    )]
    async fn download_media(
        &self,
        Parameters(params): Parameters<DownloadMediaParams>,
    ) -> Result<CallToolResult, McpError> {
        match messages::perform_download_media(
            &self.state,
            &params.message_id,
            params.chat.as_deref(),
            params.account.as_deref(),
        )
        .await
        {
            Ok(media) => json_ok(&media),
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia texto para um grupo pelo WhatsApp da Preto no Branco. chat_id é o JID do grupo (termina em @g.us). reply_to cita uma mensagem recente desse chat quando o id ainda está em memória. Não arma o assistente pessoal nem o check-in."
    )]
    async fn send_group_message(
        &self,
        Parameters(params): Parameters<SendGroupParams>,
    ) -> Result<CallToolResult, McpError> {
        match messages::perform_send_group(
            &self.state,
            &params.chat_id,
            &params.message,
            params.reply_to.as_deref(),
        )
        .await
        {
            Ok(message_id) => json_ok(
                &json!({ "sent": true, "chat_id": params.chat_id, "message_id": message_id }),
            ),
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia uma mensagem pelo WhatsApp da Preto no Branco e arma o telefone para o check-in. Enquanto o TTL durar, cada resposta direta desse número vai para CHECKIN_WEBHOOK_URL e não para o plantão, então não dispara alarme. Não usa o webhook do assistente pessoal."
    )]
    async fn send_checkin_message(
        &self,
        Parameters(params): Parameters<SendCheckinParams>,
    ) -> Result<CallToolResult, McpError> {
        match checkin::perform_send(
            &self.state,
            &params.to,
            &params.message,
            params.reply_to.as_deref(),
        )
        .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Libera o telefone do check-in. A próxima mensagem direta desse número volta a seguir o plantão, salvo se o assistente pessoal ainda estiver em espera."
    )]
    async fn close_checkin_chat(
        &self,
        Parameters(params): Parameters<CloseCheckinParams>,
    ) -> Result<CallToolResult, McpError> {
        match checkin::perform_close(&self.state, &params.to).await {
            Ok(closed) => json_ok(&json!({ "closed": closed, "to": params.to })),
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia texto pelo WhatsApp pessoal do Leonardo. to aceita telefone com DDI ou JID terminado em @g.us. reply_to cita uma mensagem recente desse chat quando o id ainda está em memória. Qualquer envio pelo pessoal, 1:1 ou grupo, só com instrução explícita e aceite claro do Leonardo no chat; nunca de forma automática. Não arma o assistente, o check-in nem o plantão. No evento personal_unanswered, responda só com send_assistant_message pela Preto no Branco."
    )]
    async fn send_personal_message(
        &self,
        Parameters(params): Parameters<SendPersonalParams>,
    ) -> Result<CallToolResult, McpError> {
        match personal::perform_send(
            &self.state,
            &params.to,
            &params.message,
            params.reply_to.as_deref(),
        )
        .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia uma mensagem pelo WhatsApp da Preto no Branco e passa a desviar a próxima resposta desse telefone para o assistente. Não envia pelo WhatsApp pessoal."
    )]
    async fn send_assistant_message(
        &self,
        Parameters(params): Parameters<SendAssistantParams>,
    ) -> Result<CallToolResult, McpError> {
        match assistant::perform_send(
            &self.state,
            &params.to,
            &params.message,
            params.reply_to.as_deref(),
        )
        .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Baixa uma imagem por HTTPS (host em MEDIA_ALLOWED_HOSTS) e envia pelo WhatsApp da Preto no Branco. to aceita telefone com DDI ou JID terminado em @g.us. Use para snapshots com URL temporária. caption e reply_to são opcionais."
    )]
    async fn send_image(
        &self,
        Parameters(params): Parameters<SendImageParams>,
    ) -> Result<CallToolResult, McpError> {
        match messages::perform_send_image(
            &self.state,
            &params.to,
            &params.url,
            params.caption,
            params.reply_to.as_deref(),
        )
        .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia um PDF ou outro documento pelo WhatsApp da Preto no Branco. to aceita telefone com DDI ou JID terminado em @g.us. Informe exatamente um de data_base64 (base64 puro ou data:<mime>;base64,...) ou url HTTPS em MEDIA_ALLOWED_HOSTS. filename, caption, reply_to e mimetype são opcionais. O arquivo decodificado tem no máximo 20 MB. Não envia pela sessão pessoal."
    )]
    async fn send_document(
        &self,
        Parameters(params): Parameters<SendDocumentParams>,
    ) -> Result<CallToolResult, McpError> {
        match messages::perform_send_document(
            &self.state,
            &params.to,
            params.data_base64.as_deref(),
            params.url.as_deref(),
            params.filename,
            params.caption,
            params.reply_to.as_deref(),
            params.mimetype.as_deref(),
        )
        .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Envia um cartão de contato pelo WhatsApp da Preto no Branco. to é o telefone de quem recebe, name o nome no cartão e phone o telefone do contato. O cartão aparece com o botão Conversar. O waid usa o JID que o WhatsApp registrou, com ou sem o nono dígito do celular brasileiro."
    )]
    async fn send_contact(
        &self,
        Parameters(params): Parameters<SendContactParams>,
    ) -> Result<CallToolResult, McpError> {
        match messages::perform_send_contact(&self.state, &params.to, &params.name, &params.phone)
            .await
        {
            Ok(message_id) => {
                json_ok(&json!({ "sent": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Devolve a conversa ao plantão. Só funciona para um telefone que esteja em espera. O plantão abre o chamado, manda o alarme e a confirmação."
    )]
    async fn escalate_to_oncall(
        &self,
        Parameters(params): Parameters<EscalateParams>,
    ) -> Result<CallToolResult, McpError> {
        match assistant::perform_escalate(&self.state, &params.to, &params.text).await {
            Ok(message_id) => {
                json_ok(&json!({ "escalated": true, "to": params.to, "message_id": message_id }))
            }
            Err(error) => tool_error(error.to_string()),
        }
    }

    #[tool(
        description = "Encerra a espera do assistente sem abrir chamado. A próxima mensagem desse telefone na Preto no Branco volta a seguir o plantão."
    )]
    async fn close_assistant_chat(
        &self,
        Parameters(params): Parameters<CloseParams>,
    ) -> Result<CallToolResult, McpError> {
        match assistant::perform_close(&self.state, &params.to).await {
            Ok(closed) => json_ok(&json!({ "closed": closed, "to": params.to })),
            Err(error) => tool_error(error.to_string()),
        }
    }
}

#[cfg(test)]
pub const MCP_INSTRUCTIONS: &str = "Você também é o assistente pessoal do Leonardo no WhatsApp particular dele. Isso é separado do plantão da Preto no Branco. Qualquer envio pelo WhatsApp pessoal, 1:1 ou grupo, só com instrução explícita e aceite claro do Leonardo no chat, usando send_personal_message. Nunca envie pelo pessoal de forma automática. O evento personal_unanswered já esperou o silêncio (silence_minutes, em geral 15). Não espere de novo. messages é a conversa das últimas 24 horas, da mais antiga para a mais nova. from_me true é o Leonardo. No personal_unanswered, fale com a pessoa só pelo WhatsApp da Preto no Branco, usando send_assistant_message, escalate_to_oncall e close_assistant_chat. Nunca responda personal_unanswered pelo WhatsApp pessoal. Não use send_whatsapp nem trigger_alarm do plantão neste fluxo. Chame a pessoa se ela está esperando uma resposta dele e a última mensagem dela continua sem resposta. Aviso de cliente também espera retorno: relato de problema, falha, instabilidade, ou texto dizendo que vão encaminhar algo para ele. Não precisa ter pergunta. Não chame quando a conversa já encerrou, quando for propaganda, código ou automação, ou quando ele já tiver respondido. Se for chamar, use send_assistant_message uma vez, de forma educada e natural. Transmita que você é o assistente pessoal do Leonardo, que ele ainda não respondeu, e pergunte se a pessoa precisa falar com ele. Se houver agenda, diga apenas que ele está ocupado ou indisponível. É proibido informar em qual reunião ele está, com quem, horários, como está o dia, ou se existe compromisso com alguém. No evento assistant_reply, se ela quer falar com ele, chame escalate_to_oncall com o pedido nas palavras dela e não avise você mesmo que o suporte foi acionado. Se ela não precisa, responda com send_assistant_message e depois close_assistant_chat. Se ficar ambíguo, pergunte uma vez. Não inicie esse fluxo com quem já está na whitelist do plantão. Não invente prazo, não prometa que ele vai atender, não repasse o conteúdo do WhatsApp particular e não escreva ao próprio Leonardo por esse fluxo. No assistant_reply, se responder com send_assistant_message, passe o message_id dessa mensagem em reply_to para citar a mensagem dela. No personal_unanswered não há mensagem da Preto no Branco para citar, então não mande reply_to. Antes de decidir ou responder, chame get_recent_messages com o telefone da pessoa para ler a conversa da janela de HISTORY_RETENTION_HOURS (padrão 24 horas) nos dois WhatsApps, inclusive o que você já mandou pela Preto no Branco. Para achar o id de um grupo da Preto no Branco pelo nome (ex.: Preto no Branco), chame list_recent_chats com query. Para grupo do WhatsApp pessoal (ex.: Equipe PnB), chame list_personal_groups. Use o id (@g.us) retornado em get_recent_messages e, no pessoal, em send_personal_message. Use isso só como contexto: não repasse o conteúdo do particular. Para enviar PDF ou outro documento pela Preto no Branco, use send_document com to e exatamente um de data_base64 ou url; filename, caption, reply_to e mimetype são opcionais. Não envie documento pelo WhatsApp pessoal.";

#[tool_handler(
    name = "whatsapp-gateway",
    version = "0.1.0",
    instructions = "Você também é o assistente pessoal do Leonardo no WhatsApp particular dele. Isso é separado do plantão da Preto no Branco. Qualquer envio pelo WhatsApp pessoal, 1:1 ou grupo, só com instrução explícita e aceite claro do Leonardo no chat, usando send_personal_message. Nunca envie pelo pessoal de forma automática. O evento personal_unanswered já esperou o silêncio (silence_minutes, em geral 15). Não espere de novo. messages é a conversa das últimas 24 horas, da mais antiga para a mais nova. from_me true é o Leonardo. No personal_unanswered, fale com a pessoa só pelo WhatsApp da Preto no Branco, usando send_assistant_message, escalate_to_oncall e close_assistant_chat. Nunca responda personal_unanswered pelo WhatsApp pessoal. Não use send_whatsapp nem trigger_alarm do plantão neste fluxo. Chame a pessoa se ela está esperando uma resposta dele e a última mensagem dela continua sem resposta. Aviso de cliente também espera retorno: relato de problema, falha, instabilidade, ou texto dizendo que vão encaminhar algo para ele. Não precisa ter pergunta. Não chame quando a conversa já encerrou, quando for propaganda, código ou automação, ou quando ele já tiver respondido. Se for chamar, use send_assistant_message uma vez, de forma educada e natural. Transmita que você é o assistente pessoal do Leonardo, que ele ainda não respondeu, e pergunte se a pessoa precisa falar com ele. Se houver agenda, diga apenas que ele está ocupado ou indisponível. É proibido informar em qual reunião ele está, com quem, horários, como está o dia, ou se existe compromisso com alguém. No evento assistant_reply, se ela quer falar com ele, chame escalate_to_oncall com o pedido nas palavras dela e não avise você mesmo que o suporte foi acionado. Se ela não precisa, responda com send_assistant_message e depois close_assistant_chat. Se ficar ambíguo, pergunte uma vez. Não inicie esse fluxo com quem já está na whitelist do plantão. Não invente prazo, não prometa que ele vai atender, não repasse o conteúdo do WhatsApp particular e não escreva ao próprio Leonardo por esse fluxo. No assistant_reply, se responder com send_assistant_message, passe o message_id dessa mensagem em reply_to para citar a mensagem dela. No personal_unanswered não há mensagem da Preto no Branco para citar, então não mande reply_to. Antes de decidir ou responder, chame get_recent_messages com o telefone da pessoa para ler a conversa da janela de HISTORY_RETENTION_HOURS (padrão 24 horas) nos dois WhatsApps, inclusive o que você já mandou pela Preto no Branco. Para achar o id de um grupo da Preto no Branco pelo nome (ex.: Preto no Branco), chame list_recent_chats com query. Para grupo do WhatsApp pessoal (ex.: Equipe PnB), chame list_personal_groups. Use o id (@g.us) retornado em get_recent_messages e, no pessoal, em send_personal_message. Use isso só como contexto: não repasse o conteúdo do particular. Para enviar PDF ou outro documento pela Preto no Branco, use send_document com to e exatamente um de data_base64 ou url; filename, caption, reply_to e mimetype são opcionais. Não envie documento pelo WhatsApp pessoal."
)]
impl rmcp::ServerHandler for GatewayMcp {}

pub fn mcp_service(
    state: AppState,
    allowed_hosts: Vec<String>,
) -> StreamableHttpService<GatewayMcp, LocalSessionManager> {
    GatewayMcp::service(state, allowed_hosts)
}

fn json_ok(value: &impl serde::Serialize) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn tool_error(message: impl Into<String>) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        message.into(),
    )]))
}

#[cfg(test)]
mod tests {
    use super::{
        DownloadMediaParams, ListPersonalGroupsParams, SendCheckinParams, SendContactParams,
        SendDocumentParams, SendGroupParams, SendImageParams, SendMessageParams,
        SendPersonalParams,
    };
    use axum::{Router, body::Body, http::Request};
    use rmcp::{
        ServerHandler,
        transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    };
    use schemars::schema_for;
    use serde_json::Value;
    use tower::ServiceExt;

    #[derive(Clone, Default)]
    struct BodyLimitProbe;

    impl ServerHandler for BodyLimitProbe {}

    #[test]
    fn send_image_schema_exposes_to_url_caption_and_reply_to() {
        let schema = schema_for!(SendImageParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["to", "url", "caption", "reply_to"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(required.iter().any(|value| value.as_str() == Some("to")));
        assert!(required.iter().any(|value| value.as_str() == Some("url")));
        assert!(
            !required
                .iter()
                .any(|value| value.as_str() == Some("caption"))
        );
        assert!(
            !required
                .iter()
                .any(|value| value.as_str() == Some("reply_to"))
        );
        let to_description = properties
            .get("to")
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            to_description.contains("@g.us"),
            "send_image to must mention group JIDs: {to_description}"
        );
        assert!(
            to_description.contains("DDI") || to_description.to_lowercase().contains("telefone"),
            "send_image to must mention phone numbers: {to_description}"
        );
    }

    #[test]
    fn send_image_params_deserialize_optional_fields() {
        let params: SendImageParams = serde_json::from_value(serde_json::json!({
            "to": "5551999999999",
            "url": "https://ha.example.com/snap.jpg?token=secret"
        }))
        .unwrap();
        assert!(params.caption.is_none());
        assert!(params.reply_to.is_none());

        let group: SendImageParams = serde_json::from_value(serde_json::json!({
            "to": "120363021033254949@g.us",
            "url": "https://ha.example.com/snap.jpg"
        }))
        .unwrap();
        assert_eq!(group.to, "120363021033254949@g.us");
    }

    #[test]
    fn send_document_schema_exposes_destination_file_and_optional_fields() {
        let schema = schema_for!(SendDocumentParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in [
            "to",
            "data_base64",
            "url",
            "filename",
            "caption",
            "reply_to",
            "mimetype",
        ] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(required.iter().any(|value| value.as_str() == Some("to")));
        for key in [
            "data_base64",
            "url",
            "filename",
            "caption",
            "reply_to",
            "mimetype",
        ] {
            assert!(
                !required.iter().any(|value| value.as_str() == Some(key)),
                "{key} must stay optional in the schema"
            );
        }
        let to_description = properties
            .get("to")
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            to_description.contains("@g.us"),
            "send_document to must mention group JIDs: {to_description}"
        );
        assert!(
            to_description.contains("DDI") || to_description.to_lowercase().contains("telefone"),
            "send_document to must mention phone numbers: {to_description}"
        );
    }

    #[test]
    fn send_document_params_deserialize_base64_or_url() {
        let base64: SendDocumentParams = serde_json::from_value(serde_json::json!({
            "to": "5551999999999",
            "data_base64": "JVBERi0xLjQK",
            "filename": "contrato.pdf"
        }))
        .unwrap();
        assert_eq!(base64.data_base64.as_deref(), Some("JVBERi0xLjQK"));
        assert!(base64.url.is_none());
        assert!(base64.caption.is_none());
        assert!(base64.reply_to.is_none());

        let group: SendDocumentParams = serde_json::from_value(serde_json::json!({
            "to": "120363021033254949@g.us",
            "url": "https://ha.example.com/contrato.pdf"
        }))
        .unwrap();
        assert_eq!(group.to, "120363021033254949@g.us");
        assert_eq!(
            group.url.as_deref(),
            Some("https://ha.example.com/contrato.pdf")
        );
    }

    #[tokio::test]
    async fn mcp_accepts_a_body_larger_than_the_old_four_megabyte_limit() {
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(crate::media::DOCUMENT_MAX_BODY_BYTES)
            .disable_allowed_hosts();
        let service = StreamableHttpService::new(
            || Ok(BodyLimitProbe),
            LocalSessionManager::default().into(),
            config,
        );
        let app = Router::new().nest_service("/mcp", service);
        let padding = "a".repeat(5 * 1024 * 1024);
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
                "padding": padding
            }
        })
        .to_string();
        assert!(body.len() > 4 * 1024 * 1024);
        assert!(body.len() < crate::media::DOCUMENT_MAX_BODY_BYTES);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("host", "localhost")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(
            response.status(),
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "MCP must accept a document-sized JSON body"
        );
    }

    #[test]
    fn send_contact_schema_exposes_to_name_and_phone_without_reply_to() {
        let schema = schema_for!(SendContactParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["to", "name", "phone"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        assert!(
            !properties.contains_key("reply_to"),
            "send_contact has no quote support"
        );
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for key in ["to", "name", "phone"] {
            assert!(
                required.iter().any(|value| value.as_str() == Some(key)),
                "missing required property {key}"
            );
        }
    }

    #[test]
    fn send_contact_params_deserialize() {
        let params: SendContactParams = serde_json::from_value(serde_json::json!({
            "to": "5551999999999",
            "name": "Ana Silva",
            "phone": "+55 51 92636-1529"
        }))
        .unwrap();
        assert_eq!(params.to, "5551999999999");
        assert_eq!(params.name, "Ana Silva");
        assert_eq!(params.phone, "+55 51 92636-1529");
    }

    #[test]
    fn send_group_schema_exposes_chat_id_message_and_reply_to() {
        let schema = schema_for!(SendGroupParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["chat_id", "message", "reply_to"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(
            required
                .iter()
                .any(|value| value.as_str() == Some("chat_id"))
        );
        assert!(
            required
                .iter()
                .any(|value| value.as_str() == Some("message"))
        );
        assert!(
            !required
                .iter()
                .any(|value| value.as_str() == Some("reply_to"))
        );
    }

    #[test]
    fn send_message_schema_exposes_to_message_and_reply_to() {
        let schema = schema_for!(SendMessageParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["to", "message", "reply_to"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(required.iter().any(|value| value.as_str() == Some("to")));
        assert!(
            required
                .iter()
                .any(|value| value.as_str() == Some("message"))
        );
        assert!(
            !required
                .iter()
                .any(|value| value.as_str() == Some("reply_to"))
        );
        let blob = json.to_string();
        assert!(
            !blob.contains("Preto no Branco") && !blob.to_lowercase().contains("plantão"),
            "send_message schema must stay generic: {blob}"
        );
        let to_description = properties
            .get("to")
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            to_description.contains("DDI") || to_description.to_lowercase().contains("telefone"),
            "send_message to must mention phone numbers: {to_description}"
        );
        assert!(
            !to_description.contains("@g.us"),
            "send_message is 1:1 and must not accept group JIDs: {to_description}"
        );
    }

    #[test]
    fn send_message_params_deserialize_optional_reply_to() {
        let params: SendMessageParams = serde_json::from_value(serde_json::json!({
            "to": "5551999999999",
            "message": "Olá"
        }))
        .unwrap();
        assert_eq!(params.to, "5551999999999");
        assert_eq!(params.message, "Olá");
        assert!(params.reply_to.is_none());

        let quoted: SendMessageParams = serde_json::from_value(serde_json::json!({
            "to": "+55 51 99999-9999",
            "message": "Recebi",
            "reply_to": "3EB0ABC"
        }))
        .unwrap();
        assert_eq!(quoted.reply_to.as_deref(), Some("3EB0ABC"));
    }

    #[test]
    fn send_checkin_schema_exposes_to_message_and_reply_to() {
        let schema = schema_for!(SendCheckinParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["to", "message", "reply_to"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
    }

    #[test]
    fn send_personal_schema_exposes_to_message_and_reply_to() {
        let schema = schema_for!(SendPersonalParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["to", "message", "reply_to"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(required.iter().any(|value| value.as_str() == Some("to")));
        assert!(
            required
                .iter()
                .any(|value| value.as_str() == Some("message"))
        );
        assert!(
            !required
                .iter()
                .any(|value| value.as_str() == Some("reply_to"))
        );
        let to_description = properties
            .get("to")
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            to_description.contains("@g.us"),
            "send_personal_message to must mention group JIDs: {to_description}"
        );
        assert!(
            to_description.contains("DDI") || to_description.to_lowercase().contains("telefone"),
            "send_personal_message to must mention phone numbers: {to_description}"
        );
    }

    #[test]
    fn send_personal_params_deserialize_optional_reply() {
        let params: SendPersonalParams = serde_json::from_value(serde_json::json!({
            "to": "5551999999999",
            "message": "já te respondo"
        }))
        .unwrap();
        assert_eq!(params.to, "5551999999999");
        assert_eq!(params.message, "já te respondo");
        assert!(params.reply_to.is_none());

        let group: SendPersonalParams = serde_json::from_value(serde_json::json!({
            "to": "120363021033254949@g.us",
            "message": "aviso no grupo"
        }))
        .unwrap();
        assert_eq!(group.to, "120363021033254949@g.us");
    }

    #[test]
    fn mcp_instructions_allow_personal_send_only_with_explicit_acceptance() {
        let instructions = super::MCP_INSTRUCTIONS;
        assert!(
            !instructions.contains("somente leitura"),
            "default MCP instructions must not say the personal WhatsApp is read-only"
        );
        assert!(instructions.contains("send_personal_message"));
        assert!(instructions.contains("send_document"));
        assert!(instructions.contains("data_base64"));
        assert!(instructions.contains("list_personal_groups"));
        assert!(instructions.contains("aceite claro do Leonardo"));
        assert!(instructions.contains("1:1 ou grupo"));
        assert!(instructions.contains("Nunca envie pelo pessoal de forma automática"));
        assert!(instructions.contains("Nunca responda personal_unanswered pelo WhatsApp pessoal"));
        assert!(instructions.contains("send_assistant_message"));
        let source = include_str!("mcp.rs");
        let needle = format!("instructions = \"{instructions}\"");
        assert!(
            source.contains(&needle),
            "tool_handler instructions must match MCP_INSTRUCTIONS"
        );
    }

    #[test]
    fn list_personal_groups_schema_exposes_optional_query() {
        let schema = schema_for!(ListPersonalGroupsParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        assert!(
            properties.contains_key("query"),
            "missing schema property query"
        );
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(!required.iter().any(|value| value.as_str() == Some("query")));
        let query_description = properties
            .get("query")
            .and_then(|value| value.get("description"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            query_description.to_lowercase().contains("acento")
                || query_description.to_lowercase().contains("nome"),
            "list_personal_groups query must mention name filter: {query_description}"
        );
    }

    #[test]
    fn list_personal_groups_params_deserialize_optional_query() {
        let empty: ListPersonalGroupsParams =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(empty.query.is_none());

        let filtered: ListPersonalGroupsParams = serde_json::from_value(serde_json::json!({
            "query": "Equipe PnB"
        }))
        .unwrap();
        assert_eq!(filtered.query.as_deref(), Some("Equipe PnB"));
    }

    #[test]
    fn list_personal_groups_description_points_to_personal_send_and_history() {
        let source = include_str!("mcp.rs");
        let start = source
            .find("async fn list_personal_groups(")
            .expect("list_personal_groups tool");
        let preceding = &source[..start];
        let description_start = preceding
            .rfind("description = \"")
            .expect("tool description");
        let description = &preceding[description_start..];
        assert!(
            description.contains("@g.us"),
            "list_personal_groups must mention @g.us chat ids: {description}"
        );
        assert!(
            description.contains("send_personal_message"),
            "list_personal_groups must mention send_personal_message: {description}"
        );
        assert!(
            description.contains("get_recent_messages"),
            "list_personal_groups must mention get_recent_messages: {description}"
        );
        assert!(
            description.contains("acento"),
            "list_personal_groups must mention accent-insensitive filter: {description}"
        );
    }

    #[test]
    fn download_media_schema_exposes_message_id_and_optional_chat() {
        let schema = schema_for!(DownloadMediaParams);
        let json = serde_json::to_value(schema).expect("schema json");
        let properties = json
            .pointer("/properties")
            .and_then(Value::as_object)
            .expect("properties");
        for key in ["message_id", "chat", "account"] {
            assert!(
                properties.contains_key(key),
                "missing schema property {key}"
            );
        }
        let required = json
            .pointer("/required")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        assert!(
            required
                .iter()
                .any(|value| value.as_str() == Some("message_id"))
        );
        assert!(!required.iter().any(|value| value.as_str() == Some("chat")));
        assert!(
            !required
                .iter()
                .any(|value| value.as_str() == Some("account"))
        );
    }

    #[test]
    fn download_media_params_deserialize_optional_fields() {
        let params: DownloadMediaParams = serde_json::from_value(serde_json::json!({
            "message_id": "3EB0DOC"
        }))
        .unwrap();
        assert_eq!(params.message_id, "3EB0DOC");
        assert!(params.chat.is_none());
        assert!(params.account.is_none());
    }

    #[test]
    fn send_contact_params_reject_missing_fields() {
        for body in [
            serde_json::json!({ "name": "Ana Silva", "phone": "5551926361529" }),
            serde_json::json!({ "to": "5551999999999", "phone": "5551926361529" }),
            serde_json::json!({ "to": "5551999999999", "name": "Ana Silva" }),
            serde_json::json!({}),
        ] {
            assert!(serde_json::from_value::<SendContactParams>(body).is_err());
        }
    }
}
