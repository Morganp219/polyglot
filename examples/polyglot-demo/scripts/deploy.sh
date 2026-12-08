#!/usr/bin/env bash
set -euo pipefail

ENV=${1:-staging}
echo "Deploying to $ENV..."
for f in dist/*.js; do
  gzip -k "$f"
done
