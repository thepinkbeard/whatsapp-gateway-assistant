#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${PHONE:?Defina PHONE em httpie/.env}"
: "${MESSAGE:?Defina MESSAGE em httpie/.env}"
http_api POST /assistant/escalate \
  to="$PHONE" \
  text="$MESSAGE"
