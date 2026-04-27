# dd-hyperliquid-recorder

An attested Hyperliquid volume oracle. **An example of how easy it is to add a new oracle to [DD](https://github.com/devopsdefender/dd).**

Polls Hyperliquid's public `userFillsByTime` endpoint for each registered (campaign, user) pair, sums per-fill notional into per-user volume, and serves the rolling tally over HTTP. Every results response carries a TDX-attested ITA token whose `attester_held_data` is the SHA-256 of the canonical results payload — verifiers can confirm the numbers were computed inside an attested enclave without trusting the operator.

## What this is and isn't

- **Is**: a complete, working oracle in ~600 lines of Rust. One crate, one binary, one workload JSON.
- **Is**: stateless across restarts. All state (campaigns, registered users, volume tallies) lives in `Arc<DashMap>`. Cattle, not pets.
- **Isn't**: a faithful clone of HuFi's `recording-oracle`. It deliberately drops API-key encryption (Hyperliquid is permissionless — addresses identify users, no secrets to store), JWT auth, Postgres, Valkey, MinIO, ccxt, and the escrow-contract integration.
- **Isn't**: production-ready. Notable gaps: no auth on `POST /campaigns` or `POST /campaigns/.../join` (anyone can create campaigns and register any address — see Auth note below); no rate limiting or backoff against Hyperliquid; no pagination past HL's 10000-fill cap; `volume_usd` is `f64` (lossy at high notional — fine for a demo, wrong for settlement).

## HTTP

```
GET  /health                          → liveness
GET  /attest                          → ITA token over the literal "dd-hyperliquid-recorder"
POST /campaigns                       → {"address":"0x..","start_ms":N,"end_ms":N}
GET  /campaigns                       → list campaigns
POST /campaigns/{addr}/join           → {"user":"0x.."} — open registration
GET  /campaigns/{addr}/results        → ITA-attested per-user volumes
```

## Verifying a result

`GET /campaigns/{addr}/results` returns:

```json
{
  "results": { "campaign": "0x..", "users": [{"user":"0x..","volume_usd":123.4, ...}], ...},
  "results_sha256": "<hex>",
  "ita_token": "<JWT>",
  "ita_error": null
}
```

To verify: re-serialize `results` with the same `serde_json` version this binary was built against (the example does not RFC 8785-canonicalize — bit-equal serialization across versions is the contract), SHA-256 it, decode the ITA JWT against [Intel's JWKS](https://api.trustauthority.intel.com/.well-known/openid-configuration), and check `attester_held_data` equals the hex of that hash followed by 32 zero bytes. If all four steps pass, the numbers were computed inside a TDX VM whose `mrtd` matches the published binary's measurement.

### Auth

Both `POST /campaigns` and `POST /campaigns/{addr}/join` are unauthenticated by design — the example showcases the attestation pattern, not auth. Hyperliquid data is fully public so unauthorized "registrations" don't leak secrets, but in production you'd gate creation behind an admin key (or read campaigns from an on-chain source) and require sign-in-with-Ethereum on join.

## Running

### Local dev (no TDX, no ITA)

```bash
cargo run
# in another shell:
curl -s localhost:5101/health
curl -s -X POST localhost:5101/campaigns \
  -H 'content-type: application/json' \
  -d '{"address":"0x0000000000000000000000000000000000000001","start_ms":1700000000000,"end_ms":1800000000000}'
curl -s -X POST localhost:5101/campaigns/0x0000000000000000000000000000000000000001/join \
  -H 'content-type: application/json' \
  -d '{"user":"0x9999999999999999999999999999999999999999"}'
curl -s localhost:5101/campaigns/0x0000000000000000000000000000000000000001/results | jq
```

`ita_token` will be `null` and `ita_error` will note that `configfs-tsm` isn't available — that's correct off-VM. The unsigned results still come back so you can develop without a TDX host.

### Runtime-deploy onto an existing DD agent VM

Substitute `${DD_ITA_API_KEY}` into the workload spec, then POST it via `dd-deploy`:

```yaml
# Anywhere in your DD_OWNER GitHub org:
- run: envsubst < workload.json.tmpl > workload.json
  env:
    DD_ITA_API_KEY: ${{ secrets.DD_ITA_API_KEY }}
- uses: devopsdefender/dd/.github/actions/dd-deploy@main
  with:
    cp-url: https://app.devopsdefender.com
    vm-name: dd-local-prod
    workload: workload.json
```

Caveat: per-workload public ingress is **boot-time only** in DD today, so a runtime-deployed recorder won't get its `rec.<agent-host>` hostname. For an exposed always-on oracle, use the boot path below.

### As `dd-local-rec` on tdx2 (recommended for "always-on")

A self-contained provisioning script in `scripts/provision-vm.sh` defines a dedicated, manually-operated libvirt VM — `dd-local-rec` — with the recorder workload baked into the boot chain so the `rec.<agent-host>` ingress is wired automatically.

Prerequisites:
- The `dd` repo checked out at `$DD_REPO_PATH` (default `~/src/dd`). The script bakes its boot-chain workloads (`mount-data`, `podman-static`, `podman-bootstrap`, `cloudflared`, `ttyd`, `dd-agent`) **read-only** from there.
- The `easyenclave-local` libvirt domain already defined on the host (i.e. the `dd-local-preview` / `dd-local-prod` VMs work).
- `DD_ITA_API_KEY` exported.

Provision and start:

```bash
export DD_ITA_API_KEY="$(cat ~/.secrets/ita_api_key)"
./scripts/provision-vm.sh --cp-url https://app.devopsdefender.com
virsh start dd-local-rec
virsh console dd-local-rec   # watch boot
```

The agent registers with prod CP and the recorder becomes reachable at `rec.dd-local-rec.<dd-host-domain>` once cloudflared publishes the tunnel.

The script does **not** auto-start the VM (matching the manually-operated model: `virsh start` and `virsh shutdown` are operator decisions, no CI involvement).

## License

MIT
