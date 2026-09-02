#!/usr/bin/env bash
source "$(dirname "$0")/_env.sh"
http --check-status --ignore-stdin GET "${BASE_URL}/health"
