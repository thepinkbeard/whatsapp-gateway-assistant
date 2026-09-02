#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
: "${GROUP_ID:?Defina GROUP_ID em httpie/.env}"
http_api DELETE /group-observers \
  group_id="$GROUP_ID"
