#!/usr/bin/env bash
set -u
cd /home/ubuntu/mev
mkdir -p logs
for f in /tmp/mev_liq.pid /tmp/mev_arb.pid /tmp/mev_ds.pid; do
  if [ -f "$f" ]; then kill "$(cat "$f")" 2>/dev/null || true; rm -f "$f"; fi
done
sleep 1
# Rust 清算套利程序（Morpho + Aave，实盘；主日志 logs/liq_run.log）
nohup ./bot-rs/target/release/mev-bot liq-bot --min-net-usd 0.50 >> logs/liq_run.log 2>&1 &
echo $! > /tmp/mev_liq.pid
# ABA 探针套利猎手（日志写入 logs/arb_run.log；标准输出/错误另存以便排查）
nohup .venv/bin/python -u probe_hunter.py >> logs/arb_stdout.log 2>&1 &
echo $! > /tmp/mev_arb.pid
# DexScreener 长尾池子价差扫描器（只读，默认 300s 一轮）
nohup .venv/bin/python -u dexscreener_scan.py --interval 300 >> logs/dexscreener_stdout.log 2>&1 &
echo $! > /tmp/mev_ds.pid
echo "已启动清算套利 (PID $(cat /tmp/mev_liq.pid)) -> tail -f logs/liq_run.log"
echo "已启动ABA套利 (PID $(cat /tmp/mev_arb.pid)) -> tail -f logs/arb_run.log"
echo "已启动长尾池扫描 (PID $(cat /tmp/mev_ds.pid)) -> tail -f logs/dexscreener.log"
