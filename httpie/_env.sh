#!/usr/bin/env bash
# shellcheck disable=SC1091
set -euo pipefail

HTTPIE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HTTPIE_DIR/.." && pwd)"

load_env_file() {
  local file="$1"
  if [[ -f "$file" ]]; then
    set -a
    # shellcheck disable=SC1090
    source "$file"
    set +a
  fi
}

load_env_file "$REPO_ROOT/.env"
load_env_file "$HTTPIE_DIR/.env"

: "${BASE_URL:=http://127.0.0.1:${PORT:-8080}}"
: "${API_KEY:?Defina API_KEY em httpie/.env (cp httpie/env.example httpie/.env) ou no .env da raiz}"

if ! command -v http >/dev/null 2>&1; then
  echo "HTTPie não encontrado. Instale com: brew install httpie" >&2
  exit 1
fi

http_api() {
  local method="$1"
  local path="$2"
  shift 2
  http --check-status --ignore-stdin "$method" "${BASE_URL}${path}" \
    "X-API-Key:${API_KEY}" \
    "$@"
}
