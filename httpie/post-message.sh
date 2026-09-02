#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${PHONE:?Defina PHONE em httpie/.env}"
: "${MESSAGE:=Olá}"
http_api POST /message \
  to="$PHONE" \
  message="$MESSAGE"
