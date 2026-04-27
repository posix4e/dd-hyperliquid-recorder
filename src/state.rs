use std::sync::Arc;

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::Serialize;

/// 0x-prefixed lowercase hex EVM address.
pub type Address = String;

/// Campaign identifier — also an EVM address in the example, but treated
/// as an opaque string. The real HuFi campaign address would be the
/// escrow contract; here it's whatever the operator made up.
pub type Campaign = String;

#[derive(Debug, Clone, Serialize)]
pub struct UserVolume {
    pub user: Address,
    /// Sum of `px * sz` across all fills inside the campaign window,
    /// quoted in USD (Hyperliquid prices are USD-denominated for perps;
    /// for the example we treat all coins as USD-quoted).
    pub volume_usd: f64,
    pub fill_count: u64,
    pub last_fill_at: Option<DateTime<Utc>>,
}

#[derive(Debug)]
pub struct CampaignState {
    pub campaign: Campaign,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Registered users → tally. Tally updated by the poller; users
    /// inserted with zero values on join.
    pub users: DashMap<Address, UserVolume>,
}

impl CampaignState {
    pub fn new(campaign: Campaign, start_ms: i64, end_ms: i64) -> Self {
        Self {
            campaign,
            start_ms,
            end_ms,
            users: DashMap::new(),
        }
    }
}

/// All in-memory state. One process, one struct, no persistence.
/// Restart wipes everything — by design.
#[derive(Debug, Default)]
pub struct AppState {
    pub campaigns: DashMap<Campaign, Arc<CampaignState>>,
    pub started_at: Option<DateTime<Utc>>,
}

impl AppState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            campaigns: DashMap::new(),
            started_at: Some(Utc::now()),
        })
    }
}
