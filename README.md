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
