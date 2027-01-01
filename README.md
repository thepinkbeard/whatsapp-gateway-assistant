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
- `GET /human-takeover` — protegido; lista conversas diretas em atendimento humano.
- `POST /message` — protegido; envia texto simples:

  ```json
  {
    "to": "5551999999999",
    "message": "Olá",
    "reply_to": "3EB0ABC"
  }
  ```

  `to` é o telefone com DDI ou o JID de um grupo (`...@g.us`) em que a sessão participa. Envio por telefone continua igual. `reply_to` é opcional. Quando vem preenchido com o `message_id` de uma mensagem recebida por este processo, a resposta cita essa mensagem. Sem o campo, ou se o id já não estiver em memória, o texto sai sem citação.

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

  `POST /message/code` — protegido; envia texto simples com o código em
  negrito. O campo `copy_code` continua obrigatório e é o trecho destacado,
  sem botão nativo:

  ```json
  {
    "to": "5551999999999",
    "message": "583921 é seu código de acesso. Não compartilhe este código.",
    "copy_code": "583921"
  }
  ```

  O botão nativo `cta_copy` não era entregue de forma confiável a alguns
  celulares.

  `POST /message/video` — protegido; baixa um MP4 por HTTPS, sobe para o
  WhatsApp e envia como vídeo, com legenda opcional:

  ```json
  {
    "to": "5551999999999",
    "url": "https://ha.pretonobran.co/local/alarme/20261125-120000_garagem.mp4",
    "caption": "Movimento na Garagem às 12:00"
  }
  ```

  Só aceita hosts listados em `MEDIA_ALLOWED_HOSTS` (sem a variável, a rota
  responde 400). Um redirecionamento para fora da lista é recusado antes de ler
  o corpo. O arquivo precisa vir como `video/mp4` (ou `application/octet-stream`)
  e ter no máximo `MEDIA_MAX_MB` (16 por padrão, até 64). Se o download falhar,
  a resposta é `502 MEDIA_DOWNLOAD_FAILED`.

  `POST /message/image` — protegido; mesma allowlist e limite de tamanho do
  vídeo. Baixa uma imagem JPEG/PNG/WebP por HTTPS e envia com legenda e
  `reply_to` opcionais. `to` é o telefone com DDI ou o JID de um grupo
  (`...@g.us`) em que a sessão participa, no mesmo roteamento de `POST /message`.
  Quando `reply_to` cita uma mensagem recebida cujo id ainda está em memória, a
  imagem responde essa mensagem; em grupo, a citação usa o autor original sem o
  sufixo de aparelho:

  ```json
  {
    "to": "5551999999999",
    "url": "https://ha.pretonobran.co/api/image_proxy/cam?token=…",
    "caption": "Pessoa na garagem",
    "reply_to": "3EB0ABC"
  }
  ```

  Content-Types aceitos: `image/jpeg`, `image/png`, `image/webp`, ou
  `application/octet-stream` (tratado como JPEG). URLs com token na query são
  baixadas na hora; logs nunca gravam a query string.

  `POST /message/document` — protegido; envia um PDF ou outro documento pela
  sessão da Preto no Branco. `to` é o telefone com DDI ou o JID de um grupo
  (`...@g.us`), no mesmo roteamento de `POST /message/image`. Informe
  exatamente um de `data_base64` ou `url`. `data_base64` aceita base64 puro
  ou o prefixo `data:<mime>;base64,...`. `url` usa a mesma allowlist HTTPS,
  checagem de redirect e hosts de `POST /message/image`. Opcionais:
  `filename`, `caption`, `reply_to` e `mimetype`. Sem `mimetype`, o gateway
  infere por magic bytes (`%PDF-` vira `application/pdf`), pela extensão do
  nome ou da URL, e cai em `application/octet-stream`. Sem `filename`, usa o
  nome da URL ou um padrão como `documento.pdf`. O arquivo decodificado tem
  no máximo 20 MB; o JSON pode chegar a 30 MB. Imagem e vídeo por URL
  continuam no limite `MEDIA_MAX_MB`.

  ```json
  {
    "to": "5551999999999",
    "data_base64": "JVBERi0xLjQK...",
    "filename": "contrato.pdf",
    "caption": "Segue o contrato",
    "reply_to": "3EB0ABC",
    "mimetype": "application/pdf"
  }
  ```

  `POST /message/contact` — protegido; envia o cartão de contato de `phone`
  para `to`. O `waid` do vCard é o número que o WhatsApp registrou (com ou
  sem o nono dígito do celular brasileiro). A resposta traz `message_id`, como em
  `POST /message`:

  ```json
  {
    "to": "5551999999999",
    "name": "Ana Silva",
    "phone": "5551926361529"
  }
  ```

  `GET /message/{id}/status` — protegido; entrega de uma mensagem enviada por
  esta API e ainda na memória (24 horas): `sent`, `server_ack`, `delivered`,
  `read` ou `failed`. Id desconhecido ou expirado responde
  `404 MESSAGE_NOT_FOUND`.

  `GET /message/{id}/media?chat=&account=` — protegido; baixa e descriptografa
  a mídia **recebida** na sessão da Preto no Branco (grupo `@g.us` ou conversa
  direta). O conteúdo não fica em disco: o gateway guarda só as chaves da
  mensagem, na mesma janela de `HISTORY_RETENTION_HOURS` do histórico (padrão
  24 horas), e busca o arquivo no WhatsApp na hora do pedido. O CDN do
  WhatsApp pode expirar o arquivo antes dessa janela; nesse caso o download
  falha mesmo com as chaves ainda gravadas. `chat` é opcional (telefone ou
  `@g.us`) e confere o chat. `account`, se vier, precisa ser `primary`. A
  resposta é JSON:

  ```json
  {
    "message_id": "3EB0DOC",
    "data_base64": "JVBERi0xLjQK...",
    "filename": "contrato.pdf",
    "mimetype": "application/pdf",
    "size": 2048,
    "media_type": "document"
  }
  ```

  O arquivo decodificado tem no máximo 20 MB (`data_base64` de 20 MB fica
  perto de 27 MB; o JSON cabe em 30 MB). Não há limite menor no gateway.
  Erros: `404 MESSAGE_NOT_FOUND` se o id não está no histórico da primary ou
  o `chat` não bate; `400 MESSAGE_HAS_NO_MEDIA` se a mensagem não tem anexo
  baixável; `400 MEDIA_TOO_LARGE` acima de 20 MB; `400 MEDIA_PRIMARY_ONLY` se
  `account=personal`; `502 MEDIA_DOWNLOAD_FAILED` se o download ou a
  descriptografia falhar; `503 WHATSAPP_NOT_CONNECTED` se a sessão primary
  estiver fora. Mensagens recebidas antes deste recurso, ou já fora das 24
  horas, não têm chave guardada.

  `POST /contacts` — protegido; grava o nome na agenda da sessão e nos
  aparelhos ligados, para o chat deixar de aparecer como contato desconhecido:

  ```json
  {
    "phone": "5551999999999",
    "full_name": "Ana Silva",
    "first_name": "Ana"
  }
  ```

- `GET /groups?q=` — protegido; lista os grupos em que a sessão da Preto no
  Branco participa. O parâmetro opcional `q` filtra pelo nome do grupo, sem
  diferenciar maiúsculas:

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
  "from_me": false,
  "has_media": false,
  "media_type": null,
  "filename": null,
  "mimetype": null,
  "size": null
}
```

`sender_phone` é o número em dígitos quando a sessão consegue resolver o LID
do remetente; caso contrário vem `null`. `sender_id` continua sendo o JID
original da mensagem.

Se `INBOUND_WEBHOOK_URL` e `INBOUND_WEBHOOK_TOKEN` estiverem definidos, toda
mensagem de texto ou áudio recebida — conversa direta ou grupo — também é
enviada para esse endpoint, com `Authorization: Bearer <token>`. Áudio vira
`[áudio] <transcrição>` (ou só `[áudio]` se a transcrição local falhar).
Mensagens enviadas pela própria sessão (`from_me`) não disparam esse webhook.
Status (`status@broadcast`), qualquer JID `@broadcast` e `@newsletter` também
não entram no histórico e não disparam plantão, assistente, check-in nem
observers. O descarte fica no log. Os observers por grupo continuam independentes.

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
}
```

Quando a mensagem traz anexo, `has_media` vem `true` e `media_type` é
`document`, `image`, `video`, `audio` ou `sticker`. `filename`, `mimetype` e
`size` vêm quando o WhatsApp os informou (`size` em bytes). Documento sem
legenda dispara o webhook com o mesmo marcador do histórico, por exemplo
`[documento: contrato.pdf]`. Os campos novos são aditivos.

## Atendimento humano

Quando a equipe responde um paciente pelo celular ou pelo WhatsApp Web, o
gateway coloca aquela conversa direta em modo humano. No horário comercial
(segunda a sexta, 08:00–17:59, `America/Sao_Paulo`) a próxima mensagem do
paciente **não** vai ao webhook do assistente. Fora desse horário, ou no
fim de semana, a mensagem segue normalmente e o modo humano é encerrado.

Se o paciente escreveu e ninguém da conta respondeu por mais de 30 minutos,
o gateway encerra o modo humano e encaminha as mensagens retidas com
`resumed_after_human_timeout: true`. Um novo envio humano recoloca o chat
em modo humano. Grupos não entram nessa regra. O número `555182456663`
sempre é encaminhado.

O gateway distingue o envio da API/MCP do envio humano pelos ids que ele
mesmo gerou (persistidos em `data/human_takeover.json`) e pelo aparelho
remetente: o eco deste companion não conta como humano; celular (aparelho
0) e outro WhatsApp Web contam. O estado sobrevive a restart.

Variáveis opcionais:

| Variável | Padrão | Notas |
| --- | --- | --- |
| `HUMAN_TAKEOVER_TIMEOUT_MINUTES` | `30` | minutos sem resposta após a mensagem do paciente |
| `HUMAN_TAKEOVER_EXEMPT_PHONES` | (só o dono) | lista separada por vírgula; `555182456663` entra sempre |

`GET /human-takeover` e a ferramenta MCP `list_human_mode_chats` listam os
chats em modo humano. Para implantar, atualize a imagem, acrescente as
variáveis se quiser mudar o padrão e reinicie o processo. O arquivo
`human_takeover.json` fica ao lado de `whatsapp.db` em `data/`.

`mentioned_me` é `true` quando `mentioned_jids` inclui o telefone ou o LID da
conta da Preto no Branco. `mentioned_jids` é a lista crua do WhatsApp (pode
vir vazia). `replied_to_me` é `true` só em grupo, quando a mensagem cita uma
mensagem enviada pela própria sessão da Preto no Branco — o `sender_id` da
citação casa com o JID de telefone ou o LID da conta, ou o `sender_phone` casa
com o telefone (incluindo o par com e sem o nono dígito brasileiro). Mensagem
enviada pela própria sessão (`from_me`) não dispara o webhook. `mentioned_me`
continua independente: menção e resposta podem vir juntas. `quote` é `null`
quando a mensagem não cita outra; senão:

```json
{
  "message_id": "3EB0QUOTE",
  "sender_id": "5551999999999@s.whatsapp.net",
  "sender_phone": "5551999999999",
  "text": "alguém viu o alerta?"
}
```

`sender_id`, `sender_phone` e `text` da citação podem ser `null` se o
WhatsApp não trouxe o trecho ou o gateway ainda não resolveu o remetente.

Os endpoints protegidos exigem `X-API-Key: <API_KEY>`.

## Histórico recente

Para o bot ler a conversa inteira, e não só a mensagem que chegou, o processo
guarda as mensagens das duas sessões em `message_history.db`, ao lado de
`WHATSAPP_DATABASE_PATH`. A janela é `HISTORY_RETENTION_HOURS` (inteiro
positivo, em horas). Sem a variável, ou se ela vier vazia, o padrão continua
24 horas — o mesmo comportamento de antes. Trinta dias são `720`. Entram:

- na Preto no Branco: conversa direta e grupo, dos dois lados, inclusive o que
  esta API enviou (texto, botões, código, vídeo, imagem, documento);
- na sessão pessoal: conversa direta, dos dois lados; e o que `send_personal_message` enviou a um grupo. Mensagens de grupo recebidas na sessão pessoal continuam fora do histórico.

Status, lista de transmissão (`@broadcast`), newsletter, reações e edições não entram. Mídia sem legenda vira um
marcador como `[áudio]`, `[imagem]` ou `[documento: nome.pdf]`. Mensagens
recebidas na primary com anexo guardam as chaves de download (não o arquivo)
pelo mesmo prazo de `HISTORY_RETENTION_HOURS`, para `download_media` e `GET /message/{id}/media`. O arquivo em si continua fora do disco. O CDN do WhatsApp pode expirar a mídia antes dessa janela; o download então falha. Notas de voz
são baixadas e transcritas localmente com whisper.cpp (português); o texto
guardado e enviado aos webhooks fica `[áudio] <transcrição>`, ou só `[áudio]`
se o modelo/ffmpeg/whisper estiverem ausentes, a nota for longa demais, ou a
transcrição falhar/estourar o tempo. Nada passa da janela configurada: mensagens mais
antigas não são gravadas, a leitura ignora o que passou da janela e uma
limpeza a cada 10 minutos apaga as linhas vencidas. Mensagens de antes de o
processo subir não entram. Se um evento atrasado chegar com timestamp fora da
janela (relógio, reentrega), `record` ignora.

`GET /messages/recent?chat=&account=&limit=` — protegido; devolve as últimas
mensagens de uma conversa ainda na janela de `HISTORY_RETENTION_HOURS`, da mais antiga para a mais nova:

- `chat`: telefone com DDI (conversa direta) ou o `chat_id` de um grupo
  (`...@g.us`). Por telefone, só conversa direta aparece.
- `account`: `primary`, `personal` ou `all` (padrão).
- `limit`: padrão 30, máximo 200.

```json
{
  "messages": [
    {
      "account": "primary",
      "message_id": "3EB0TEST",
      "chat_id": "5551888888888@s.whatsapp.net",
      "phone": "555188888888",
      "is_group": false,
      "from_me": false,
      "sender_name": "Carlos",
      "kind": "text",
      "text": "preciso de ajuda",
      "timestamp": "2026-09-02T11:00:00Z",
      "has_media": false,
      "media_type": null,
      "filename": null,
      "mimetype": null,
      "size": null
    }
  ]
}
```

`phone` é o telefone da outra pessoa na conversa direta (no grupo, de quem
enviou), sem o 9 depois do DDD em celular brasileiro. Essa forma de 12
dígitos continua sendo a chave de histórico, whitelist, check-in e
assistente. O envio consulta o WhatsApp e entrega no JID registrado, com
ou sem o 9. `from_me` true é a própria conta. `sender_name` vem `null` no
que esta API enviou.

`GET /messages/chats?account=&query=&limit=` — protegido; lista conversas
(diretas e grupos) com tráfego na janela de `HISTORY_RETENTION_HOURS` (padrão
24 horas), da mais recente para a mais antiga. Serve para descobrir o `id` que `GET /messages/recent` e
`get_recent_messages` aceitam — em especial o `@g.us` de um grupo, que um
filtro por telefone não encontra.

- `account`: `primary`, `personal` ou `all` (padrão).
- `query`: substring opcional no nome (case e acento indiferentes). Ex.:
  `branco` casa com `Preto no Branco`.
- `limit`: padrão 30, máximo 200.

```json
{
  "chats": [
    {
      "account": "primary",
      "id": "120363021033254949@g.us",
      "name": "Preto no Branco",
      "is_group": true,
      "timestamp": "2026-11-28T15:00:00Z"
    },
    {
      "account": "personal",
      "id": "555188888888",
      "name": "Carlos",
      "is_group": false,
      "timestamp": "2026-11-28T14:30:00Z"
    }
  ]
}
```

`id` é o telefone normalizado na conversa direta, ou o `chat_id` `@g.us` no
grupo. `name` é o assunto do grupo ou o push name do contato quando o gateway
já viu um; fica `null` se só houve envio de saída ou se a busca do assunto do
grupo ainda não teve sucesso. Só entra conversa com mensagem na janela de
`HISTORY_RETENTION_HOURS` — um grupo silencioso não aparece. Na sessão pessoal, grupo só entra no
histórico quando `send_personal_message` enviou para ele.

## Sessão pessoal

Com `PERSONAL_WHATSAPP_DATABASE_PATH`, o processo abre uma segunda sessão em outro SQLite. O QR e o status dela ficam em `GET /whatsapp/personal/qr` e `GET /whatsapp/personal/status`. Os grupos em que essa sessão já participa ficam em `GET /whatsapp/personal/groups?q=` (protegido): cada item traz `id` (chat_id terminado em `@g.us`), `name` (assunto) e `size`. O parâmetro opcional `q` filtra pelo nome, sem diferenciar maiúsculas nem acentos. Sem a sessão pessoal a rota não existe; desconectada, responde `PERSONAL_NOT_CONNECTED`. Os endpoints atuais continuam na sessão da Preto no Branco, e `POST /message` não coloca ninguém em espera. O envio pelo WhatsApp pessoal existe só na ferramenta MCP `send_personal_message` (`to` aceita telefone com DDI ou JID `@g.us`) e só deve ser usado com instrução explícita e aceite claro do Leonardo, em conversa direta ou grupo. Esse envio não arma o assistente, o check-in nem o plantão.

Essa sessão se anuncia indisponível. Ela continua recebendo as mensagens, e o telefone principal segue com as notificações. A sessão da Preto no Branco continua se anunciando disponível.

A sessão pessoal guarda só conversa direta, dos dois lados, pelas últimas `PERSONAL_HISTORY_HOURS` (padrão 24). Grupo, status, lista de transmissão e newsletter são ignorados. Se a outra pessoa escreve e ninguém responde por `PERSONAL_SILENCE_MINUTES` (padrão 15), a API faz `POST` em `PERSONAL_WEBHOOK_URL`:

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

`messages` vai da mais antiga para a mais nova e só inclui o que restou de `PERSONAL_HISTORY_HOURS` (padrão 24). `from_me` true é a pessoa dona do aparelho. Esse webhook não usa `INBOUND_WEBHOOK_URL`. Sem `PERSONAL_WEBHOOK_URL`, a sessão pareia, mas o silêncio não dispara.

O primeiro contato sai pela Preto no Branco, em `POST /assistant/message`:

```json
{ "to": "5551888888888", "message": "Oi, Ana. Sou o assistente do Leonardo." }
```

Isso envia pela sessão principal e segura o telefone por `PERSONAL_ASSISTANT_TTL_HOURS` (padrão 24). Enquanto a espera durar, a próxima mensagem direta desse número na Preto no Branco não vai para o plantão. Vai para `PERSONAL_WEBHOOK_URL` como `assistant_reply`, com o texto e o histórico pessoal da janela de `PERSONAL_HISTORY_HOURS` (padrão 24). Grupo e qualquer outro número seguem o webhook de sempre.

`POST /assistant/escalate` só aceita um telefone em espera. Tira a espera e reenvia um `inbound_message` para `INBOUND_WEBHOOK_URL`, como se a pessoa tivesse escrito na Preto no Branco:

```json
{ "to": "5551888888888", "text": "preciso falar com ele agora" }
```

`POST /assistant/close` tira a espera sem avisar o plantão:

```json
{ "to": "5551888888888" }
```

A resposta é `{ "closed": true }` quando havia espera.

## Check-in

Canal separado do assistente pessoal. Não usa `PERSONAL_WEBHOOK_URL`.

Com `CHECKIN_WEBHOOK_URL` e `CHECKIN_WEBHOOK_SECRET`, `send_checkin_message`
envia pela Preto no Branco e arma o telefone por `CHECKIN_TTL_HOURS` (padrão
24). Enquanto a espera durar, **cada** resposta direta desse número vai para
`CHECKIN_WEBHOOK_URL` (`Authorization: Bearer <CHECKIN_WEBHOOK_SECRET>`) como
`checkin_reply`, e **não** para `INBOUND_WEBHOOK_URL`. Isso não dispara o
alarme do plantão. `close_checkin_chat` libera o telefone. Grupo continua no
webhook de plantão.

```json
{
  "event": "checkin_reply",
  "pending_phone": "5551888888888",
  "message": {
    "event": "inbound_message",
    "message_id": "3EB0TEST",
    "is_group": false,
    "chat_id": "5551888888888@s.whatsapp.net",
    "sender_id": "5551888888888@s.whatsapp.net",
    "sender_phone": "5551888888888",
    "sender_name": "Carlos",
    "text": "ciente",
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
  }
}
```

O assistente pessoal (`send_assistant_message` / `PERSONAL_WEBHOOK_URL`) e
`escalate_to_oncall` continuam como estão. Se o mesmo telefone estiver armado
nos dois, o check-in ganha e a resposta não vai ao plantão.

Com `MCP_TOKEN`, as ferramentas existem em `POST /mcp` (`Authorization: Bearer <MCP_TOKEN>`), com os nomes `send_message`, `send_assistant_message`, `send_personal_message`, `list_personal_groups`, `send_image`, `send_document`, `send_contact`, `send_group_message`, `send_checkin_message`, `close_checkin_chat`, `escalate_to_oncall`, `close_assistant_chat`, `list_recent_chats`, `get_recent_messages`, `download_media` e `list_human_mode_chats`. `send_message` envia texto 1:1 pela sessão principal (`to`, `message` e `reply_to` opcional) sem exigir `PERSONAL_*` nem `CHECKIN_*` e sem armar espera. `send_personal_message` envia pela sessão pessoal (`to`, `message`, `reply_to` opcional); `to` aceita telefone com DDI ou JID terminado em `@g.us`. Sem a sessão pessoal habilitada a ferramenta responde que ela não está habilitada; desconectada, que não está conectada. `send_group_message` recebe `chat_id` (`...@g.us`), `message` e `reply_to` opcional. `send_checkin_message` recebe `to`, `message` e `reply_to` opcional. `send_image` usa a mesma allowlist `MEDIA_ALLOWED_HOSTS` que `POST /message/image`; `to` aceita telefone com DDI ou JID terminado em `@g.us`. `send_document` envia PDF ou outro arquivo pela sessão da Preto no Branco (`to`, exatamente um de `data_base64` ou `url`; `filename`, `caption`, `reply_to` e `mimetype` opcionais). `to` aceita telefone com DDI ou JID terminado em `@g.us`. O arquivo decodificado tem no máximo 20 MB. `url` segue a mesma allowlist de `send_image`. `send_contact` envia o mesmo cartão de `POST /message/contact` (`to`, `name`, `phone`). `list_recent_chats` lista conversas da janela de `HISTORY_RETENTION_HOURS` (padrão 24 horas; mesmos parâmetros de `GET /messages/chats`) — use `query` com o nome do grupo (ex.: `Preto no Branco`) e passe o `id` retornado em `get_recent_messages`. Na sessão pessoal, grupo só entra nessa lista quando houve envio gravado na janela; para descobrir os grupos em que o WhatsApp pessoal já participa, use `list_personal_groups` (`query` opcional, case e acento indiferentes). Cada item traz `id` (`chat_id` terminado em `@g.us`) e `name`; esse `id` serve em `send_personal_message` e `get_recent_messages`. Sem a sessão pessoal habilitada a ferramenta responde que ela não está habilitada; desconectada, que não está conectada. `get_recent_messages` lê o [histórico recente](#histórico-recente) com os mesmos parâmetros de `GET /messages/recent`. Cada mensagem traz `has_media`, `media_type`, `filename`, `mimetype` e `size`. `download_media` baixa o anexo recebido na primary (`message_id`; `chat` e `account` opcionais) e devolve `data_base64`, `filename`, `mimetype`, `size` e `media_type`, no mesmo limite de 20 MB e na mesma janela de `HISTORY_RETENTION_HOURS` de `GET /message/{id}/media`. O CDN do WhatsApp pode expirar o arquivo antes dessa janela. O host precisa estar em `MCP_ALLOWED_HOSTS`. As ferramentas do assistente pessoal continuam exigindo a sessão pessoal. O prompt para o Grok está em [`docs/assistente-pessoal.md`](docs/assistente-pessoal.md).

Exemplos prontos para a CLI do HTTPie estão em [`httpie/`](httpie/README.md).

## Celular brasileiro e o nono dígito

Envio por telefone não assume mais que o WhatsApp registra o celular sem o
9. Para `55` + DDD + celular, o gateway consulta `is_on_whatsapp` com as
duas formas (com e sem o 9) e envia para a que estiver registrada. Vale
para texto, botões, código, vídeo, imagem, documento, cartão, assistente, check-in e
`send_personal_message`, nas duas sessões. Grupo (`@g.us`) e número de
outro país seguem iguais.

A consulta fica em memória por 24 horas: o registro no WhatsApp quase não
muda nesse intervalo. Esse cache é independente de `HISTORY_RETENTION_HOURS`.

Se a consulta falhar ou a sessão estiver desconectada na hora de resolver
o JID, entra `BR_NINTH_DIGIT_KEEP_DDDS` (padrão `11-28`): esses DDDs
mantêm o 9, os demais tiram. Aceita lista e intervalo, por exemplo
`11,21-28,51`. Se a consulta responder e nenhuma das duas formas estiver
registrada, a API devolve `400` com `Phone number is not registered on
WhatsApp`, o mesmo erro de antes.

## Transcrição de áudio (local)

Áudio recebido (PTT OGG/Opus tipicamente) é convertido com `ffmpeg` e
transcrito com `whisper-cli` no próprio host — sem OpenAI, Groq ou HTTP STT.
O resultado alimenta o histórico (`GET /messages/recent` / MCP
`get_recent_messages`), o webhook de plantão, os group observers e o store do
assistente pessoal.

Variáveis (todas opcionais; os padrões batem com a imagem Docker):

| Variável | Padrão | Notas |
| --- | --- | --- |
| `TRANSCRIBE_ENABLED` | `true` | `false`/`0`/`off` desliga e deixa `[áudio]` |
| `WHISPER_MODEL_PATH` | `/opt/whisper/ggml-base.bin` | `base` multilíngue; aponte para `small` se montar outro arquivo |
| `WHISPER_BIN` | `whisper-cli` | no `PATH` da imagem |
| `FFMPEG_BIN` | `ffmpeg` | no `PATH` da imagem |
| `TRANSCRIBE_TIMEOUT_SECS` | `45` | mata ffmpeg/whisper se passarem do limite |
| `TRANSCRIBE_MAX_SECONDS` | `120` | ignora notas mais longas que isso |
| `WHISPER_THREADS` | `2` | modestos para não esgotar a VPS |

Idioma fixo: `pt`. Logs registram `message_id`, duração, motivo de falha e
tempo decorrido — nunca os bytes do áudio nem o texto completo da transcrição.

## Docker

```bash
cp .env.example .env
docker compose up --build
```

O Compose monta `./data` em `/app/data`, portanto a sessão WhatsApp e os
webhooks de grupo sobreviverão à recriação do container.

A imagem runtime (`debian:bookworm-slim`) inclui `ffmpeg`, `whisper-cli`
(compilado de whisper.cpp **v1.9.6** num estágio separado) e o modelo
multilíngue `ggml-base.bin` (~142 MB, SHA-256 `60ed5bc3…` verificado no build a
partir de [ggerganov/whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp)).
Tamanho medido localmente (linux/arm64, 28/11/2026): **687 MB** no total (~142 MB
do modelo, o resto é debian-slim, a cadeia do ffmpeg e o binário Rust). O modelo
`small` não vai na imagem; monte-o e aponte `WHISPER_MODEL_PATH` se precisar.
Estágios de whisper/modelo ficam em cache do Buildx e não recompilam a cada
mudança de `src/`.

## Deploy

O workflow [deploy.yml](.github/workflows/deploy.yml) publica uma imagem
`linux/amd64` no GHCR (`ghcr.io/thepinkbeard/whatsapp-gateway-assistant`), nas
tags `latest` e o commit curto, usando `GITHUB_TOKEN`. Ele não entra no
servidor.

O compose de produção fica em `/root/apps/whatsapp-gateway` e aponta para
`latest`. Um timer no servidor puxa essa tag, recria o container e chama
`/health`. Se o health falhar, a imagem anterior volta a subir. O `.env` e o
diretório `data` ficam só no servidor:

```bash
mkdir -p /root/apps/whatsapp-gateway
install -m 600 /dev/null /root/apps/whatsapp-gateway/.env
nano /root/apps/whatsapp-gateway/.env
```

O workflow autentica no GHCR com o `GITHUB_TOKEN` do próprio job
(`packages: write`). Não usa secrets do Docker Hub.
