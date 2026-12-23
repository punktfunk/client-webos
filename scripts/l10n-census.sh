#!/bin/sh
# Punktfunk's text census over this repo, run from the Punktfunk this repo pins: it counts the
# English literals a person reads that aren't messages yet. A count may fall, never rise. After
# moving text to messages: `sh scripts/l10n-census.sh --update`.
set -eu
cd "$(dirname "$0")/.."
checkout=$(cargo metadata --format-version 1 | python3 -c '
import json, os, sys
meta = json.load(sys.stdin)
print(next(os.path.dirname(os.path.dirname(p["manifest_path"]))
           for p in meta["packages"] if p["name"] == "pf-l10n"))')
exec python3 "$checkout/scripts/l10n-census.py" . --surface webos=src "$@"
