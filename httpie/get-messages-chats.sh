#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${ACCOUNT:=all}"
: "${LIMIT:=30}"
ARGS=("account==${ACCOUNT}" "limit==${LIMIT}")
if [[ -n "${CHAT_QUERY:-}" ]]; then
  ARGS+=("query==${CHAT_QUERY}")
fi
http_api GET /messages/chats "${ARGS[@]}"
