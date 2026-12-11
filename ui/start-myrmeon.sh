#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || "$1" != /* ]]; then
    printf 'Usage: bash start-myrmeon.sh /absolute/path/to/python [port]\n' >&2
    exit 2
fi
python=$1
port=18512
if [[ $# -eq 2 ]]; then
    port=$2
fi
cd -- "$(dirname -- "$0")"
export PYTHONDONTWRITEBYTECODE=1
if [[ -n "${MYRMEON_CPU_AFFINITY_CONFIG:-}" ]]; then
    bin_directory=${MYRMEON_UI_BIN_DIR:-"$PWD/../bin"}
    exec "$bin_directory/myrmeon-supervisor" --cpu-ui "$MYRMEON_CPU_AFFINITY_CONFIG" "$python" "$PWD/dashboard.py" "$port"
fi
exec "$python" -m streamlit run dashboard.py --server.address 127.0.0.1 --server.port "$port"
