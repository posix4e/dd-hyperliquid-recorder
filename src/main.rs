mod attest;
mod hyperliquid;
mod state;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Json},
    routing::{get, post},
    Router,
};
use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    attest::{mint_ita, report_data_from_hex, sha256_hex, tdx_quote},
    hyperliquid::{fill_usd, user_fills_by_time},
    state::{AppState, Campaign, CampaignState, UserVolume},
};

#[derive(Clone)]
struct App {
    state: Arc<AppState>,
    http: Client,
    poll_interval: Duration,
    ita_api_key: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,dd_hyperliquid_recorder=debug".into()),
        )
        .init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(5101);
    let poll_secs: u64 = std::env::var("POLL_INTERVAL_SECS")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(60);
    let ita_api_key = std::env::var("DD_ITA_API_KEY").ok();
    if ita_api_key.is_none() {
        warn!("DD_ITA_API_KEY not set; /attest will fail until configured");
    }

    let app = App {
        state: AppState::new(),
        http: Client::builder().timeout(Duration::from_secs(30)).build()?,
        poll_interval: Duration::from_secs(poll_secs),
        ita_api_key,
    };

    // Spawn the background poller before serving — first sweep happens
    // `poll_interval` after start so the first request after boot
    // returns whatever's already in memory (zeros for fresh state).
    let poller = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(poller.poll_interval);
        // Skip the immediate-fire on the first tick; otherwise we hammer
        // HL with empty-state polls before any campaign exists.
        tick.tick().await;
        loop {
            tick.tick().await;
            sweep(&poller).await;
        }
    });

    let router = Router::new()
        .route("/health", get(health))
        .route("/campaigns", get(list_campaigns).post(create_campaign))
        .route("/campaigns/{addr}/join", post(join_campaign))
        .route("/campaigns/{addr}/results", get(campaign_results))
        .route("/attest", get(attest_self))
        .with_state(app);

    let addr: SocketAddr = format!("0.0.0.0:{port}").parse()?;
    info!("listening on {addr}");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

// ── handlers ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct Health {
    ok: bool,
    started_at: Option<chrono::DateTime<Utc>>,
}

async fn health(State(app): State<App>) -> Json<Health> {
    Json(Health {
        ok: true,
        started_at: app.state.started_at,
    })
}

#[derive(Deserialize)]
struct CreateCampaign {
    address: Campaign,
    start_ms: i64,
    end_ms: i64,
}

#[derive(Serialize)]
struct CampaignSummary {
    address: Campaign,
    start_ms: i64,
    end_ms: i64,
    user_count: usize,
}

async fn list_campaigns(State(app): State<App>) -> Json<Vec<CampaignSummary>> {
    let mut out: Vec<_> = app
        .state
        .campaigns
        .iter()
        .map(|kv| CampaignSummary {
            address: kv.value().campaign.clone(),
            start_ms: kv.value().start_ms,
            end_ms: kv.value().end_ms,
            user_count: kv.value().users.len(),
        })
        .collect();
    out.sort_by(|a, b| a.address.cmp(&b.address));
    Json(out)
}

async fn create_campaign(
    State(app): State<App>,
    Json(req): Json<CreateCampaign>,
) -> Result<Json<CampaignSummary>, ApiError> {
    if req.end_ms <= req.start_ms {
        return Err(ApiError::bad_request("end_ms must be > start_ms"));
    }
    let addr = normalize_addr(&req.address)?;
    let cs = Arc::new(CampaignState::new(addr.clone(), req.start_ms, req.end_ms));
    app.state.campaigns.insert(addr.clone(), cs.clone());
    Ok(Json(CampaignSummary {
        address: cs.campaign.clone(),
        start_ms: cs.start_ms,
        end_ms: cs.end_ms,
        user_count: 0,
    }))
}

#[derive(Deserialize)]
struct JoinRequest {
    user: String,
}

async fn join_campaign(
    State(app): State<App>,
    Path(addr): Path<String>,
    Json(req): Json<JoinRequest>,
) -> Result<StatusCode, ApiError> {
    let addr = normalize_addr(&addr)?;
    let user = normalize_addr(&req.user)?;
    let cs = app
        .state
        .campaigns
        .get(&addr)
        .ok_or_else(|| ApiError::not_found("campaign"))?
        .clone();
    cs.users.entry(user.clone()).or_insert_with(|| UserVolume {
        user,
        volume_usd: 0.0,
        fill_count: 0,
        last_fill_at: None,
    });
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct ResultsPayload {
    campaign: Campaign,
    start_ms: i64,
    end_ms: i64,
    computed_at: chrono::DateTime<Utc>,
    /// Sorted ascending by user address so the canonical hash is
    /// deterministic across replicas.
    users: Vec<UserVolume>,
}

#[derive(Serialize)]
struct AttestedResults {
    results: ResultsPayload,
    results_sha256: String,
    /// ITA-issued JWT whose `attester_held_data` is the sha256 of the
    /// canonical `results` payload. None if minting failed (off-VM, no
    /// API key, or Intel rejected) — the unsigned results are still
    /// returned so callers can see what would have been signed.
    ita_token: Option<String>,
    ita_error: Option<String>,
}

async fn campaign_results(
    State(app): State<App>,
    Path(addr): Path<String>,
) -> Result<Json<AttestedResults>, ApiError> {
    let addr = normalize_addr(&addr)?;
    let cs = app
        .state
        .campaigns
        .get(&addr)
        .ok_or_else(|| ApiError::not_found("campaign"))?
        .clone();

    let mut users: Vec<UserVolume> = cs.users.iter().map(|kv| kv.value().clone()).collect();
    users.sort_by(|a, b| a.user.cmp(&b.user));
    let payload = ResultsPayload {
        campaign: cs.campaign.clone(),
        start_ms: cs.start_ms,
        end_ms: cs.end_ms,
        computed_at: Utc::now(),
        users,
    };

    let canonical = serde_json::to_vec(&payload)
        .map_err(|e| ApiError::internal(format!("canonicalize: {e}")))?;
    let sha = sha256_hex(&canonical);

    let (token, err) = match attest_payload(&app, &sha).await {
        Ok(t) => (Some(t), None),
        Err(e) => {
            warn!("ITA mint failed: {e:#}");
            (None, Some(format!("{e:#}")))
        }
    };

    Ok(Json(AttestedResults {
        results: payload,
        results_sha256: sha,
        ita_token: token,
        ita_error: err,
    }))
}

#[derive(Serialize)]
struct AttestSelf {
    sha256: String,
    ita_token: Option<String>,
    ita_error: Option<String>,
}

/// `/attest` — bind the literal string "dd-hyperliquid-recorder" to a
/// TDX quote. Useful for proving "this binary is running in TDX" before
/// any campaign exists.
async fn attest_self(State(app): State<App>) -> Json<AttestSelf> {
    let payload = b"dd-hyperliquid-recorder";
    let sha = sha256_hex(payload);
    let (token, err) = match attest_payload(&app, &sha).await {
        Ok(t) => (Some(t), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    Json(AttestSelf {
        sha256: sha,
        ita_token: token,
        ita_error: err,
    })
}

async fn attest_payload(app: &App, sha256: &str) -> anyhow::Result<String> {
    let api_key = app
        .ita_api_key
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("DD_ITA_API_KEY unset"))?;
    let inblob = report_data_from_hex(sha256)?;
    let quote = tdx_quote(&inblob)?;
    mint_ita(&app.http, api_key, &quote, None).await
}

// ── poller ──────────────────────────────────────────────────────────────

async fn sweep(app: &App) {
    // Snapshot first so we don't hold the campaign-map lock while
    // making network calls — a slow HL response would otherwise stall
    // /campaigns/* reads.
    let snapshot: Vec<Arc<CampaignState>> = app
        .state
        .campaigns
        .iter()
        .map(|kv| kv.value().clone())
        .collect();

    for cs in snapshot {
        let users: Vec<String> = cs.users.iter().map(|kv| kv.key().clone()).collect();
        for user in users {
            match user_fills_by_time(&app.http, &user, cs.start_ms, cs.end_ms).await {
                Ok(fills) => {
                    // `+ 0.0` normalizes negative-zero from f64 summation;
                    // serde_json serializes -0.0 verbatim and it looks like
                    // a bug in the response.
                    let volume_usd: f64 = fills.iter().map(fill_usd).sum::<f64>() + 0.0;
                    let fill_count = fills.len() as u64;
                    let last_fill_at = fills.iter().map(|f| f.at).max();
                    cs.users.insert(
                        user.clone(),
                        UserVolume {
                            user,
                            volume_usd,
                            fill_count,
                            last_fill_at,
                        },
                    );
                }
                Err(e) => warn!(
                    campaign = %cs.campaign,
                    user = %user,
                    "hyperliquid poll failed: {e:#}"
                ),
            }
        }
    }
}

// ── helpers ─────────────────────────────────────────────────────────────

/// Normalize to lowercase 0x-prefixed 40-hex. Strict: rejects anything
/// else so the canonical JSON over which we attest is stable.
fn normalize_addr(s: &str) -> Result<String, ApiError> {
    let s = s.trim();
    let body = s.strip_prefix("0x").unwrap_or(s);
    if body.len() != 40 || !body.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("address must be 0x + 40 hex chars"));
    }
    Ok(format!("0x{}", body.to_ascii_lowercase()))
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    msg: String,
}

impl ApiError {
    fn bad_request(m: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            msg: m.into(),
        }
    }
    fn not_found(m: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            msg: format!("{} not found", m.into()),
        }
    }
    fn internal(m: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            msg: m.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        (self.status, Json(serde_json::json!({"error": self.msg}))).into_response()
    }
}
