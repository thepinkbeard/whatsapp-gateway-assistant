#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
TO="${TO:-${PHONE:-}}"
: "${TO:?Defina TO ou PHONE em httpie/.env}"
if [[ -n "${DOCUMENT_BASE64:-}" && -n "${DOCUMENT_URL:-}" ]]; then
  echo "Defina só DOCUMENT_BASE64 ou DOCUMENT_URL" >&2
  exit 1
fi
if [[ -z "${DOCUMENT_BASE64:-}" && -z "${DOCUMENT_URL:-}" ]]; then
  echo "Defina DOCUMENT_BASE64 ou DOCUMENT_URL em httpie/.env" >&2
  exit 1
fi
args=(to="$TO")
if [[ -n "${DOCUMENT_BASE64:-}" ]]; then
  args+=(data_base64="$DOCUMENT_BASE64")
fi
if [[ -n "${DOCUMENT_URL:-}" ]]; then
  args+=(url="$DOCUMENT_URL")
fi
if [[ -n "${FILENAME:-}" ]]; then
  args+=(filename="$FILENAME")
fi
if [[ -n "${CAPTION:-}" ]]; then
  args+=(caption="$CAPTION")
fi
if [[ -n "${REPLY_TO:-}" ]]; then
  args+=(reply_to="$REPLY_TO")
fi
if [[ -n "${MIMETYPE:-}" ]]; then
  args+=(mimetype="$MIMETYPE")
fi
http_api POST /message/document "${args[@]}"
