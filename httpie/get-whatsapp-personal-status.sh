#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
http_api GET /whatsapp/personal/status
