#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${PHONE:?Defina PHONE em httpie/.env}"
: "${ACCOUNT:=all}"
: "${LIMIT:=30}"
http_api GET /messages/recent "chat==${PHONE}" "account==${ACCOUNT}" "limit==${LIMIT}"
