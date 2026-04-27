//! Thin client for the Hyperliquid info endpoint.
//!
//! Single concern: given a user address and a time range, return all
//! fills as parsed `Fill` records. Pagination per HL docs caps at 2000
//! per response and 10000 most recent overall — for the example we
//! issue one request and accept the cap.

use chrono::{DateTime, TimeZone, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};

const HL_INFO_URL: &str = "https://api.hyperliquid.xyz/info";

#[derive(Serialize)]
struct UserFillsByTimeRequest<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    user: &'a str,
    #[serde(rename = "startTime")]
    start_time: i64,
    #[serde(rename = "endTime")]
    end_time: i64,
    #[serde(rename = "aggregateByTime")]
    aggregate_by_time: bool,
}

/// Subset of HL's fill schema. HL returns `px` and `sz` as strings;
/// we parse them as we sum so a malformed entry fails loudly instead
/// of silently zeroing volume.
#[derive(Debug, Clone, Deserialize)]
pub struct RawFill {
    pub coin: String,
    pub px: String,
    pub sz: String,
    pub side: String,
    pub time: i64,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // `coin` and `side` are parsed but not yet surfaced in result JSON
pub struct Fill {
    pub coin: String,
    pub px: f64,
    pub sz: f64,
    pub side: String,
    pub at: DateTime<Utc>,
}

impl TryFrom<RawFill> for Fill {
    type Error = anyhow::Error;
    fn try_from(r: RawFill) -> Result<Self, Self::Error> {
        Ok(Self {
            coin: r.coin,
            px: r.px.parse()?,
            sz: r.sz.parse()?,
            side: r.side,
            at: Utc
                .timestamp_millis_opt(r.time)
                .single()
                .ok_or_else(|| anyhow::anyhow!("bad fill timestamp {}", r.time))?,
        })
    }
}

pub async fn user_fills_by_time(
    http: &Client,
    user: &str,
    start_ms: i64,
    end_ms: i64,
) -> anyhow::Result<Vec<Fill>> {
    // `aggregate_by_time: false` — return raw fills, one row per trade.
    // With aggregation HL collapses same-millisecond fills into one row
    // and we'd be guessing how it volume-weights `px`; raw fills make
    // `sum(px * sz)` an unambiguous total notional.
    let body = UserFillsByTimeRequest {
        kind: "userFillsByTime",
        user,
        start_time: start_ms,
        end_time: end_ms,
        aggregate_by_time: false,
    };
    let resp = http.post(HL_INFO_URL).json(&body).send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("hyperliquid {status}: {body}");
    }
    let raw: Vec<RawFill> = resp.json().await?;
    raw.into_iter().map(Fill::try_from).collect()
}

/// USD volume of a single fill: `px * sz`. Hyperliquid's perp pairs are
/// USD-quoted so this is the dollar notional moved.
pub fn fill_usd(f: &Fill) -> f64 {
    f.px * f.sz
}
