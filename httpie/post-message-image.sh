#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${IMAGE_URL:?Defina IMAGE_URL em httpie/.env}"
: "${CAPTION:=}"
TO="${TO:-${PHONE:-}}"
: "${TO:?Defina TO ou PHONE em httpie/.env}"
args=(to="$TO" url="$IMAGE_URL")
if [[ -n "$CAPTION" ]]; then
  args+=(caption="$CAPTION")
fi
if [[ -n "${REPLY_TO:-}" ]]; then
  args+=(reply_to="$REPLY_TO")
fi
http_api POST /message/image "${args[@]}"
