"""Flashbots Relay / Bundle submission client skeleton (DRY_RUN by default).

Demonstrates how `X-Flashbots-Signature` is constructed locally using
eth-account without ever exposing any key externally. When DRY_RUN=true
(the default), bundles are only validated and printed — never transmitted.
"""

from __future__ import annotations

import json
from typing import Any

import aiohttp
from eth_account import Account
from eth_account.messages import encode_defunct
from eth_utils import keccak

from bot.config import Config


class FlashbotsBundleClient:
    def __init__(self, cfg: Config) -> None:
        self.cfg = cfg

    def build_signature_header(self, raw_body: str, auth_private_key: str) -> str:
        """Build the `X-Flashbots-Signature` header: `<address>:<signature>`."""
        acct = Account.from_key(auth_private_key)
        body_hash_hex = "0x" + keccak(text=raw_body).hex()
        msg = encode_defunct(text=body_hash_hex)
        signed = acct.sign_message(msg)
        return f"{acct.address}:0x{signed.signature.hex()}"

    def build_bundle_payload(
        self,
        signed_txs: list[str],
        target_block: int,
        reverting_tx_hashes: list[str] | None = None,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {
            "txs": signed_txs,
            "blockNumber": hex(target_block),
        }
        if reverting_tx_hashes:
            params["revertingTxHashes"] = reverting_tx_hashes
        return {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_sendBundle",
            "params": [params],
        }

    async def send_bundle(
        self,
        signed_txs: list[str],
        target_block: int,
        reverting_tx_hashes: list[str] | None = None,
    ) -> dict[str, Any]:
        payload = self.build_bundle_payload(signed_txs, target_block, reverting_tx_hashes)
        raw_body = json.dumps(payload, separators=(",", ":"))

        if self.cfg.dry_run:
            return {
                "dry_run": True,
                "relay_url": self.cfg.flashbots_relay_url,
                "payload": payload,
                "note": "DRY_RUN=true; bundle was NOT sent to relay.",
            }

        if not self.cfg.flashbots_auth_key:
            raise RuntimeError(
                "FLASHBOTS_AUTH_KEY is empty in local .env. Refusing to send unsigned bundle."
            )

        sig_header = self.build_signature_header(raw_body, self.cfg.flashbots_auth_key)
        headers = {
            "Content-Type": "application/json",
            "X-Flashbots-Signature": sig_header,
        }
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=10)) as session:
            async with session.post(self.cfg.flashbots_relay_url, data=raw_body, headers=headers) as resp:
                resp.raise_for_status()
                return await resp.json()
