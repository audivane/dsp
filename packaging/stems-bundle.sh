#!/usr/bin/env bash
# Usage: stems-bundle.sh <archive.zip | folder> <dest-dir> [<notices-file>]
#        stems-bundle.sh --verify <archive.zip | folder>
# R48 requires a pin for each included slot. AUDIVANE_STEMS_BUNDLE_SUMS is only for
# explicitly selecting a single flat native or ONNX bundle.
set -euo pipefail
exec python3 -I "$(dirname "${BASH_SOURCE[0]}")/stems-bundle.py" "$@"
