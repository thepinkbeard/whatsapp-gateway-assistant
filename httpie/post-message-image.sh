#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${PHONE:?Defina PHONE em httpie/.env}"
: "${IMAGE_URL:?Defina IMAGE_URL em httpie/.env}"
: "${CAPTION:=}"
args=(to="$PHONE" url="$IMAGE_URL")
if [[ -n "$CAPTION" ]]; then
  args+=(caption="$CAPTION")
fi
if [[ -n "${REPLY_TO:-}" ]]; then
  args+=(reply_to="$REPLY_TO")
fi
http_api POST /message/image "${args[@]}"
