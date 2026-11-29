#!/usr/bin/env bash
# Workflow gate between build and push: run the test suite inside the freshly built runner image
# (it carries the source, the toolchain and the native libraries), so a broken runner is never
# pushed.
set -euo pipefail

IMAGE="${PHANTOMCI_IMAGE:-phantomci:latest}"

docker run --rm --entrypoint cargo --workdir /phantom_ci "$IMAGE" test --locked
