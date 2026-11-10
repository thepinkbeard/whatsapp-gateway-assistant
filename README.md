# WhatsApp API

Gateway HTTP pequeno para enviar mensagens de texto usando `whatsapp-rust` 0.7 (a cópia em `third_party/whatsapp-rust` cifra uma cópia para os outros aparelhos da própria conta) e uma sessão SQLite persistida em `./data/whatsapp.db`.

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
    "message": "Olá",
    "reply_to": "3EB0ABC"
  }
  ```

  `reply_to` é opcional. Quando vem preenchido com o `message_id` de uma mensagem direta recebida por este processo, a resposta cita essa mensagem. Sem o campo, ou se o id já não estiver em memória, o texto sai sem citação.

  `POST /message/buttons` — protegido; envia uma mensagem interativa com até três respostas rápidas. O título de cada botão tem no máximo 20 caracteres:

  ```json
  {
    "to": "5551999999999",
    "message": "O servidor caiu",
    "buttons": [
      { "id": "accept", "title": "Vou atender" },
      { "id": "handoff", "title": "Chamar outro" }
    ]
  }
  ```

  O toque volta no webhook de entrada como texto. O valor é o `id` do botão.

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

  `POST /contacts` — protegido; grava o nome na agenda da sessão e nos
  aparelhos ligados, para o chat deixar de aparecer como contato desconhecido:

  ```json
  {
    "phone": "5551999999999",
    "full_name": "Ana Silva",
    "first_name": "Ana"
  }
  ```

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

Se `INBOUND_WEBHOOK_URL` e `INBOUND_WEBHOOK_TOKEN` estiverem definidos, toda
mensagem de texto recebida — conversa direta ou grupo — também é enviada para
esse endpoint, com `Authorization: Bearer <token>`. Mensagens enviadas pela
própria sessão (`from_me`) não disparam esse webhook. Os observers por grupo
continuam independentes.

```json
{
  "event": "inbound_message",
  "message_id": "3EB0TEST",
  "is_group": false,
  "chat_id": "5551888888888@s.whatsapp.net",
  "sender_id": "5551888888888@s.whatsapp.net",
  "sender_phone": "5551888888888",
  "sender_name": "Carlos",
  "text": "preciso de ajuda",
  "timestamp": "2026-09-02T11:00:00+00:00"
}
```

Os endpoints protegidos exigem `X-API-Key: <API_KEY>`.

## Sessão pessoal

Com `PERSONAL_WHATSAPP_DATABASE_PATH`, o processo abre uma segunda sessão, só de leitura, em outro SQLite. O QR e o status dela ficam em `GET /whatsapp/personal/qr` e `GET /whatsapp/personal/status`. Os endpoints atuais continuam na sessão da Preto no Branco, e `POST /message` não coloca ninguém em espera.

Essa sessão se anuncia indisponível. Ela continua recebendo as mensagens, e o telefone principal segue com as notificações. A sessão da Preto no Branco continua se anunciando disponível.

A sessão pessoal guarda só conversa direta, dos dois lados, pelas últimas `PERSONAL_HISTORY_HOURS` (padrão 24). Grupo, status e newsletter são ignorados. Se a outra pessoa escreve e ninguém responde por `PERSONAL_SILENCE_MINUTES` (padrão 15), a API faz `POST` em `PERSONAL_WEBHOOK_URL`:

```json
{
  "event": "personal_unanswered",
  "account": "personal",
  "role": "secondary",
  "chat_id": "5551888888888@s.whatsapp.net",
  "sender_phone": "5551888888888",
  "sender_name": "Ana",
  "silence_minutes": 15,
  "messages": [
    {
      "message_id": "B",
      "from_me": false,
      "sender_name": "Ana",
      "text": "consegue falar agora?",
      "timestamp": "2026-11-02T14:10:00Z"
    }
  ]
}
```

`messages` vai da mais antiga para a mais nova e só inclui o que restou das últimas 24 horas. `from_me` true é a pessoa dona do aparelho. Esse webhook não usa `INBOUND_WEBHOOK_URL`. Sem `PERSONAL_WEBHOOK_URL`, a sessão pareia, mas o silêncio não dispara.

O primeiro contato sai pela Preto no Branco, em `POST /assistant/message`:

```json
{ "to": "5551888888888", "message": "Oi, Ana. Sou o assistente do Leonardo." }
```

Isso envia pela sessão principal e segura o telefone por `PERSONAL_ASSISTANT_TTL_HOURS` (padrão 24). Enquanto a espera durar, a próxima mensagem direta desse número na Preto no Branco não vai para o plantão. Vai para `PERSONAL_WEBHOOK_URL` como `assistant_reply`, com o texto e o histórico pessoal da janela de 24 horas. Grupo e qualquer outro número seguem o webhook de sempre.

`POST /assistant/escalate` só aceita um telefone em espera. Tira a espera e reenvia um `inbound_message` para `INBOUND_WEBHOOK_URL`, como se a pessoa tivesse escrito na Preto no Branco:

```json
{ "to": "5551888888888", "text": "preciso falar com ele agora" }
```

`POST /assistant/close` tira a espera sem avisar o plantão:

```json
{ "to": "5551888888888" }
```

A resposta é `{ "closed": true }` quando havia espera.

Com `MCP_TOKEN`, as mesmas três ações existem em `POST /mcp` (`Authorization: Bearer <MCP_TOKEN>`), com os nomes `send_assistant_message`, `escalate_to_oncall` e `close_assistant_chat`. O host precisa estar em `MCP_ALLOWED_HOSTS`. Sem a sessão pessoal, o MCP não sobe. O prompt para o Grok está em [`docs/assistente-pessoal.md`](docs/assistente-pessoal.md).

Exemplos prontos para a CLI do HTTPie estão em [`httpie/`](httpie/README.md).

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
`.env.example` como referência, defina uma `API_KEY` segura e limite as
permissões desse arquivo:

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
Como o domínio configurado é público, a API key será a única barreira de acesso
até que você configure uma lista de IPs permitidos ou uma rede privada no
Traefik.

Configure estes secrets no repositório GitHub:

- `DOCKER_USERNAME` e `DOCKER_PASSWORD` — use um token de acesso do Docker Hub
  como senha, não a senha da conta;
- `SERVER_IP`, `SERVER_USERNAME` e `SSH_PRIVATE_KEY`.

`SSH_PRIVATE_KEY` deve conter a chave privada completa. A chave pública
correspondente precisa estar em `~/.ssh/authorized_keys` do usuário definido
em `SERVER_USERNAME` no servidor.
