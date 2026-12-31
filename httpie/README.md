# Exemplos HTTPie

Requisições prontas para a CLI do [HTTPie](https://httpie.io/). A API precisa estar no ar (`cargo run` ou Docker).

## Preparar

```bash
brew install httpie
cp httpie/env.example httpie/.env
# edite API_KEY (a mesma do .env da raiz) e GROUP_ID / WEBHOOK_*
```

`httpie/.env` não vai para o git. Os scripts também leem o `.env` da raiz do repositório; se `API_KEY` já estiver lá, basta definir `BASE_URL` e os dados do grupo.

## Rodar

Na raiz do repo:

```bash
./httpie/get-health.sh
./httpie/get-whatsapp-status.sh
./httpie/get-whatsapp-qr.sh
./httpie/get-groups.sh
./httpie/get-groups-search.sh          # usa GROUP_QUERY
./httpie/put-group-observers.sh        # cadastra/atualiza o webhook
./httpie/get-group-observers.sh
./httpie/delete-group-observers.sh
./httpie/post-message.sh
./httpie/post-message-code.sh
./httpie/post-message-image.sh          # usa TO ou PHONE, IMAGE_URL, CAPTION opcional
./httpie/post-message-document.sh       # usa TO ou PHONE, DOCUMENT_BASE64 ou DOCUMENT_URL
./httpie/get-messages-recent.sh        # usa PHONE; ACCOUNT e LIMIT opcionais
./httpie/get-message-media.sh          # usa MESSAGE_ID; CHAT e ACCOUNT opcionais
./httpie/get-messages-chats.sh         # ACCOUNT, LIMIT e CHAT_QUERY opcionais
./httpie/get-whatsapp-personal-status.sh
./httpie/get-whatsapp-personal-qr.sh
./httpie/post-assistant-message.sh      # usa PHONE e MESSAGE
./httpie/post-assistant-escalate.sh     # usa PHONE e MESSAGE
./httpie/post-assistant-close.sh        # usa PHONE
```

Fluxo típico do observador: listar grupos → copiar o `id` para `GROUP_ID` no `.env` → `put-group-observers.sh` → conferir com `get-group-observers.sh`.

## Na mão, sem script

O arquivo `.env` **não** exporta variáveis para o zsh. Sem `source`, `"$API_KEY"` vai vazio e a API responde `401`.

```bash
set -a && source .env && set +a
http GET :8080/health
http GET :8080/groups q==fiscal X-API-Key:"$API_KEY"
http PUT :8080/group-observers X-API-Key:"$API_KEY" \
  group_id=120363021033254949@g.us \
  url=https://exemplo.com/hooks/whatsapp \
  bearer_token=segredo
```

Em HTTPie, `q==fiscal` vira query string (`?q=fiscal`). Campos `chave=valor` em PUT/POST/DELETE vão no JSON. Header da API: `X-API-Key`, não Bearer — o Bearer é só o token enviado ao webhook de destino.
