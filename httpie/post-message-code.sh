#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${PHONE:?Defina PHONE em httpie/.env}"
: "${COPY_CODE:?Defina COPY_CODE em httpie/.env}"
: "${MESSAGE:=${COPY_CODE} é seu código de acesso. Não compartilhe este código.}"
http_api POST /message/code \
  to="$PHONE" \
  message="$MESSAGE" \
  copy_code="$COPY_CODE"
