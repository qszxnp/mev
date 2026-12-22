use crate::config::Config;
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{keccak256, Address, Bytes, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

/// Flashbots Relay / Bundle client.
///
/// Safety invariant: when `cfg.dry_run` is `true`, bundles are NEVER signed or
/// transmitted over the network.
pub struct FlashbotsBundleClient {
    http: Client,
    relay_url: String,
    dry_run: bool,
    auth_key: String,
}

impl FlashbotsBundleClient {
    pub fn new(cfg: &Config) -> Result<Self> {
        let http = Client::builder()
            .user_agent("mev-bot-rs/0.1")
            .timeout(Duration::from_secs(10))
            .build()
            .context("failed to build Flashbots HTTP client")?;
        Ok(Self {
            http,
            relay_url: cfg.flashbots_relay_url.clone(),
            dry_run: cfg.dry_run,
            auth_key: cfg.flashbots_auth_key.clone(),
        })
    }

    /// Build `X-Flashbots-Signature: <address>:<signature>` per Flashbots spec:
    /// sign the EIP-191 personal message of `"0x" + hex(keccak256(raw_body))`.
    pub fn build_signature_header(raw_body: &str, auth_private_key: &str) -> Result<String> {
        let signer: PrivateKeySigner = auth_private_key
            .parse()
            .context("invalid FLASHBOTS_AUTH_KEY")?;
        // Flashbots auth: sign the 0x-prefixed hex string of keccak256(raw_body).
        let body_hash_hex = format!("{:#x}", keccak256(raw_body.as_bytes()));
        let sig = signer
            .sign_message_sync(body_hash_hex.as_bytes())
            .context("failed to sign Flashbots auth header")?;
        Ok(format!("{:#x}:0x{}", signer.address(), alloy_primitives::hex::encode(sig.as_bytes())))
    }

    pub fn build_bundle_payload(
        signed_txs: &[String],
        target_block: u64,
        reverting_tx_hashes: Option<&[String]>,
    ) -> Value {
        let mut params = json!({
            "txs": signed_txs,
            "blockNumber": format!("0x{target_block:x}"),
        });
        if let Some(reverts) = reverting_tx_hashes {
            if !reverts.is_empty() {
                params["revertingTxHashes"] = json!(reverts);
            }
        }
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_sendBundle",
            "params": [params],
        })
    }

    pub async fn send_bundle(
        &self,
        signed_txs: &[String],
        target_block: u64,
        reverting_tx_hashes: Option<&[String]>,
    ) -> Result<Value> {
        self.send_bundle_to_relay(&self.relay_url, signed_txs, target_block, reverting_tx_hashes)
            .await
    }

    /// Send the same bundle to multiple relays (parallel, returns per-relay results).
    pub async fn send_bundle_to_relays(
        &self,
        relays: &[String],
        signed_txs: &[String],
        target_block: u64,
        reverting_tx_hashes: Option<&[String]>,
    ) -> Vec<(String, Result<Value>)> {
        let futures: Vec<_> = relays
            .iter()
            .map(|url| async move {
                let res = self
                    .send_bundle_to_relay(url, signed_txs, target_block, reverting_tx_hashes)
                    .await;
                (url.clone(), res)
            })
            .collect();
        futures_util::future::join_all(futures).await
    }

    pub async fn send_bundle_to_relay(
        &self,
        relay_url: &str,
        signed_txs: &[String],
        target_block: u64,
        reverting_tx_hashes: Option<&[String]>,
    ) -> Result<Value> {
        let payload = Self::build_bundle_payload(signed_txs, target_block, reverting_tx_hashes);
        let raw_body = serde_json::to_string(&payload)?;

        if self.dry_run {
            return Ok(json!({
                "dry_run": true,
                "relay_url": relay_url,
                "payload": payload,
                "note": "DRY_RUN=true; bundle was NOT sent to relay."
            }));
        }

        if self.auth_key.is_empty() {
            return Err(anyhow!(
                "FLASHBOTS_AUTH_KEY is empty in local .env. Refusing to send unsigned bundle."
            ));
        }

        let sig_header = Self::build_signature_header(&raw_body, &self.auth_key)?;
        let resp = self
            .http
            .post(relay_url)
            .header("Content-Type", "application/json")
            .header("X-Flashbots-Signature", sig_header)
            .body(raw_body)
            .send()
            .await
            .context("Flashbots relay HTTP request failed")?;
        let status = resp.status();
        let val: Value = resp
            .json()
            .await
            .with_context(|| format!("invalid Flashbots response (HTTP {status})"))?;
        Ok(val)
    }
}

/// Sign an EIP-1559 (type 2) transaction locally and return its `0x`-prefixed
/// RLP-encoded raw transaction hex string.
#[allow(clippy::too_many_arguments)]
pub fn sign_eip1559_tx(
    private_key: &str,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
    input: Bytes,
) -> Result<String> {
    let signer: PrivateKeySigner = private_key
        .parse()
        .context("invalid EXECUTOR_PRIVATE_KEY")?;
    let tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(to),
        value,
        input,
        access_list: Default::default(),
    };
    let sig = signer
        .sign_hash_sync(&tx.signature_hash())
        .context("failed to sign EIP-1559 tx")?;
    let signed = tx.into_signed(sig);
    let mut raw = Vec::new();
    signed.encode_2718(&mut raw);
    Ok(format!("0x{}", alloy_primitives::hex::encode(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flashbots_signature_header_format() {
        // Well-known Hardhat test key #0 (never holds real funds)
        let dummy_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let header = FlashbotsBundleClient::build_signature_header(r#"{"test":1}"#, dummy_key)
            .expect("signature header should build");
        let (addr, sig) = header.split_once(':').expect("format <addr>:<sig>");
        assert_eq!(addr.to_lowercase(), "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");
        assert!(sig.starts_with("0x"));
        assert_eq!(sig.len(), 132); // 0x + 65 bytes * 2
    }

    #[test]
    fn test_sign_eip1559_tx_encodes_type_2() {
        let dummy_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let raw = sign_eip1559_tx(
            dummy_key,
            1,
            0,
            Address::ZERO,
            U256::ZERO,
            210_000,
            20_000_000_000,
            1_000_000_000,
            Bytes::new(),
        )
        .expect("should sign");
        assert!(raw.starts_with("0x02"));
    }
}
