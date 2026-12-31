#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${MESSAGE_ID:?Defina MESSAGE_ID em httpie/.env}"
args=()
if [[ -n "${CHAT:-}" ]]; then
  args+=("chat==${CHAT}")
fi
if [[ -n "${ACCOUNT:-}" ]]; then
  args+=("account==${ACCOUNT}")
fi
http_api GET "/message/${MESSAGE_ID}/media" "${args[@]}"
