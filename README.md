# WhatsApp API

Gateway HTTP pequeno para enviar mensagens de texto usando `whatsapp-rust` 0.7 e uma sessão SQLite persistida em `./data/whatsapp.db`.

## Executar localmente

```bash
cp .env.example .env
# defina uma API_KEY segura no arquivo .env
cargo run
```

Na primeira inicialização, consulte `GET /whatsapp/qr` com `X-API-Key` para obter o texto do QR que deve ser renderizado e escaneado pelo WhatsApp. A sessão é mantida no banco SQLite e não exige novo pareamento após reiniciar, desde que `data/` seja preservado.

## Endpoints

- `GET /health` — público.
- `GET /whatsapp/status` — protegido.
- `GET /whatsapp/qr` — protegido.
- `POST /message` — protegido; envia texto simples:

  ```json
  {
    "to": "5551999999999",
    "message": "Olá"
  }
  ```

  `POST /message/code` — protegido; envia uma mensagem interativa com botão
  nativo **Copiar código**. O código é colocado em negrito automaticamente no
  texto quando aparece no campo `message`:

  ```json
  {
    "to": "5551999999999",
    "message": "583921 é seu código de acesso. Não compartilhe este código.",
    "copy_code": "583921"
  }
  ```

  Esse recurso usa uma mensagem interativa `cta_copy` do protocolo WhatsApp
  Web. Não é um template oficial `AUTHENTICATION` da Meta, portanto a
  renderização pode variar entre clientes do WhatsApp.

- `GET /groups?q=` — protegido; lista os grupos em que a sessão participa.
  O parâmetro opcional `q` filtra pelo nome do grupo, sem diferenciar
  maiúsculas:

  ```json
  {
    "groups": [
      {
        "id": "120363021033254949@g.us",
        "name": "Equipe Fiscal",
        "size": 12
      }
    ]
  }
  ```

- `PUT /group-observers` — protegido; cadastra ou atualiza o webhook de um
  grupo. O `bearer_token` é enviado ao endpoint de destino, não à API:

  ```json
  {
    "group_id": "120363021033254949@g.us",
    "url": "https://exemplo.com/hooks/whatsapp",
    "bearer_token": "segredo"
  }
  ```

- `GET /group-observers` — protegido; lista os cadastros. O token é mascarado.
- `DELETE /group-observers` — protegido; remove o webhook de um grupo:

  ```json
  {
    "group_id": "120363021033254949@g.us"
  }
  ```

Quando alguém envia texto (ou mídia com caption) em um grupo observado, a API
faz `POST` no endpoint cadastrado com `Authorization: Bearer <token>`:

```json
{
  "event": "group_message",
  "message_id": "3EB0TEST",
  "group_id": "120363021033254949@g.us",
  "sender_id": "140535792717872:80@lid",
  "sender_phone": "5551999999999",
  "sender_name": "Ana",
  "text": "olá",
  "timestamp": "2026-09-02T11:00:00+00:00",
  "from_me": false
}
```

`sender_phone` é o número em dígitos quando a sessão consegue resolver o LID
do remetente; caso contrário vem `null`. `sender_id` continua sendo o JID
original da mensagem.

Os endpoints protegidos exigem `X-API-Key: <API_KEY>`.

Exemplos prontos para a CLI do HTTPie estão em [`httpie/`](httpie/README.md).

## MCP

O gateway pode expor um servidor MCP Streamable HTTP em `/mcp`, no mesmo
processo da API. A autenticação é **outra chave**: `Authorization: Bearer
<MCP_AUTH_TOKEN>`. Não reutiliza `API_KEY`. Se `MCP_AUTH_TOKEN` estiver vazio,
o endpoint não é montado. Se for igual a `API_KEY`, o processo recusa subir.

O histórico de conversas **não** vai para o SQLite. O índice fica em RAM
(mensagens ao vivo, envios deste processo e HistorySync quando o celular
mandar), com TTL de 48h e teto de 10 mil mensagens. Depois de um restart,
"conversas de hoje" só funciona se o WhatsApp mandar um sync recente ou se
novas mensagens chegarem.

Tools:

- `whatsapp_status` — sessão ligada?
- `list_groups` — grupos da sessão
- `find_chats` — busca por nome, telefone ou JID
- `list_recent_chats` — atividade no período (`since`, padrão: hoje em America/Sao_Paulo)
- `get_chat_messages` — corpo da conversa (`older=true` pede histórico extra ao celular)
- `unanswered_chats` — última mensagem não é sua (DMs por padrão)
- `send_text` — texto para telefone ou JID (DM/grupo)
- `reply_text` — responde citando uma mensagem já vista no índice

Cliente Cursor:

```json
{
  "mcpServers": {
    "whatsapp-gateway": {
      "url": "https://whatsapp-gateway.pretonobran.co/mcp",
      "headers": {
        "Authorization": "Bearer <MCP_AUTH_TOKEN>"
      }
    }
  }
}
```

`MCP_ALLOWED_HOSTS` precisa incluir o hostname público (já vai no Compose).

## Docker

```bash
cp .env.example .env
docker compose up --build
```

O Compose monta `./data` em `/app/data`, portanto a sessão WhatsApp e os
webhooks de grupo sobreviverão à recriação do container.

## Deploy com GitHub Actions e Traefik

O workflow [deploy.yml](.github/workflows/deploy.yml) publica uma imagem para
`linux/amd64`, compatível com o servidor atual, e faz o deploy pelo digest da
imagem publicada, evitando a ambiguidade de uma tag `latest`. Antes do primeiro
deploy, crie no servidor `/root/apps/whatsapp-gateway/.env`, usando
`.env.example` como referência, defina uma `API_KEY` segura (e, se for usar
o MCP, um `MCP_AUTH_TOKEN` diferente) e limite as permissões desse arquivo:

```bash
mkdir -p /root/apps/whatsapp-gateway
install -m 600 /dev/null /root/apps/whatsapp-gateway/.env
nano /root/apps/whatsapp-gateway/.env
```

O workflow assume que `SERVER_USERNAME` tem permissão para escrever em
`/root/apps/whatsapp-gateway` (normalmente, `root`). Se usar um usuário sem
privilégios, ajuste esse caminho e as permissões no workflow antes do deploy.

O servidor também deve possuir a rede Docker externa `proxy`, o Traefik nessa
rede, e os nomes de `entrypoint` e `certresolver` configurados no Compose. A
API não expõe porta diretamente no host: o acesso ocorre pelo Traefik.
Como o domínio configurado é público, a API key e o `MCP_AUTH_TOKEN` (se
habilitado) serão as barreiras de acesso até que você configure uma lista de
IPs permitidos ou uma rede privada no Traefik.

Configure estes secrets no repositório GitHub:

- `DOCKER_USERNAME` e `DOCKER_PASSWORD` — use um token de acesso do Docker Hub
  como senha, não a senha da conta;
- `SERVER_IP`, `SERVER_USERNAME` e `SSH_PRIVATE_KEY`.

`SSH_PRIVATE_KEY` deve conter a chave privada completa. A chave pública
correspondente precisa estar em `~/.ssh/authorized_keys` do usuário definido
em `SERVER_USERNAME` no servidor.
