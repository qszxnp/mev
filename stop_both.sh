#!/usr/bin/env bash
cd /home/ubuntu/mev
for f in /tmp/mev_liq.pid /tmp/mev_arb.pid /tmp/mev_ds.pid; do
  if [ -f "$f" ]; then
    pid=$(cat "$f")
    kill "$pid" 2>/dev/null && echo "stopped PID $pid"
    rm -f "$f"
  fi
done
