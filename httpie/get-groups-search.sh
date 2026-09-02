#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${GROUP_QUERY:=}"
http_api GET /groups "q==${GROUP_QUERY}"
