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

Os endpoints protegidos exigem `X-API-Key: <API_KEY>`.

## Docker

```bash
cp .env.example .env
docker compose up --build
```

O Compose monta `./data` em `/app/data`, portanto a sessão sobreviverá à recriação do container.
