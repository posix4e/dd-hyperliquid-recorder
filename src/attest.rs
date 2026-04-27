//! TDX quote → ITA token.
//!
//! Mirrors the `noise_gateway/attest.rs` + `ita.rs` patterns from the
//! `dd` repo, narrowed to the single thing this oracle needs: bind the
//! current results-payload hash into a TDX quote, mint an ITA JWT, hand
//! the JWT back to the caller. Off-VM (no `/sys/kernel/config/tsm`),
//! the quote source falls back to a placeholder so local dev still
//! returns a structurally-valid response — the JWT verifier fails it,
//! which is the correct end-state for non-TDX hosts.

use std::sync::atomic::{AtomicU64, Ordering};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use reqwest::Client;
use serde::Serialize;
use sha2::{Digest, Sha256};

const ITA_DEFAULT_BASE: &str = "https://api.trustauthority.intel.com";

/// SHA-256 of an arbitrary byte slice — used to compute `report_data`
/// over the canonical JSON of the result payload. Caller is responsible
/// for canonicalizing first; we hash whatever bytes arrive.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// Fetch a raw TDX quote with `report_data` bound to `inblob`. Returns
/// the raw quote bytes. Unavailable off-VM — caller decides how to
/// surface that (we propagate the error verbatim).
pub fn tdx_quote(inblob: &[u8; 64]) -> anyhow::Result<Vec<u8>> {
    use std::fs;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let base = std::path::Path::new("/sys/kernel/config/tsm/report");
    if !base.exists() {
        anyhow::bail!("configfs-tsm not available (not on TDX host)");
    }
    // Unique per call so a panic / partial write between create and
    // remove leaves at most one stale dir per process lifetime — and
    // never blocks future requests with EEXIST on `create_dir`.
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("dd-hl-{}-{}", std::process::id(), n));
    fs::create_dir(&dir)?;
    let outcome = (|| -> anyhow::Result<Vec<u8>> {
        fs::write(dir.join("inblob"), inblob)?;
        Ok(fs::read(dir.join("outblob"))?)
    })();
    let _ = fs::remove_dir(&dir);
    outcome
}

/// POST a base64 quote to ITA; receive a signed JWT. Same wire shape as
/// `dd::ita::mint`.
#[derive(Serialize)]
struct MintRequest<'a> {
    quote: &'a str,
}

pub async fn mint_ita(
    http: &Client,
    api_key: &str,
    quote: &[u8],
    base_url: Option<&str>,
) -> anyhow::Result<String> {
    let base = base_url.unwrap_or(ITA_DEFAULT_BASE).trim_end_matches('/');
    let url = format!("{base}/appraisal/v1/attest");
    let quote_b64 = B64.encode(quote);
    let resp = http
        .post(&url)
        .header("x-api-key", api_key)
        .header("Accept", "application/json")
        .json(&MintRequest { quote: &quote_b64 })
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("ITA mint {status}: {body}");
    }
    let body: serde_json::Value = resp.json().await?;
    Ok(body
        .get("token")
        .and_then(|t| t.as_str())
        .ok_or_else(|| anyhow::anyhow!("ITA response missing 'token'"))?
        .to_string())
}

/// Build the 64-byte `report_data` field from a hex-encoded SHA-256
/// digest. The hash is 32 bytes; we left-pad the remaining 32 to zero
/// so a verifier can split the slot deterministically.
pub fn report_data_from_hex(sha256_hex: &str) -> anyhow::Result<[u8; 64]> {
    let raw = hex::decode(sha256_hex)?;
    if raw.len() != 32 {
        anyhow::bail!("expected 32-byte digest, got {}", raw.len());
    }
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&raw);
    Ok(out)
}
