#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${GROUP_ID:?Defina GROUP_ID em httpie/.env}"
: "${WEBHOOK_URL:?Defina WEBHOOK_URL em httpie/.env}"
: "${WEBHOOK_BEARER_TOKEN:?Defina WEBHOOK_BEARER_TOKEN em httpie/.env}"
http_api PUT /group-observers \
  group_id="$GROUP_ID" \
  url="$WEBHOOK_URL" \
  bearer_token="$WEBHOOK_BEARER_TOKEN"
