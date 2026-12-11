#!/bin/bash
# Starts the doorbell client in the background (e.g. for autostart).
cd "$(dirname "$0")"
.venv/bin/python -m doorbell_client > /dev/null 2>&1 & disown
