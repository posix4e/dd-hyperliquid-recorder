#!/usr/bin/env bash
# provision-vm.sh — define `dd-local-rec` on the tdx2 host.
#
# A dedicated, manually-operated TDX agent VM that boots with the
# dd-hyperliquid-recorder workload baked in. The recorder is a boot
# workload (not runtime-deployed) because per-workload public ingress
# (`rec.<agent-host>`) is boot-time only in DD today.
#
# Reads boot-chain workloads (mount-data, podman-static, podman-bootstrap,
# cloudflared, ttyd, dd-agent) from a checked-out copy of the upstream dd
# repo at $DD_REPO_PATH. Read-only — never writes there.
#
# Usage:
#   export DD_ITA_API_KEY="$(cat ~/.secrets/ita_api_key)"
#   ./scripts/provision-vm.sh --cp-url https://app.devopsdefender.com
#   virsh start dd-local-rec
#   virsh console dd-local-rec
#
# Env (with defaults):
#   DD_REPO_PATH      ~/src/dd
#   DD_RELEASE_TAG    latest    # tag of the dd-agent binary release
#   DD_ITA_API_KEY    required  # passed into the agent + recorder workloads

set -euo pipefail

CP_URL=""
DRY_RUN="${DRY_RUN:-no}"
while [ $# -gt 0 ]; do
  case "$1" in
    --cp-url)   CP_URL="$2"; shift 2 ;;
    --dry-run)  DRY_RUN=yes; shift ;;
    -h|--help)
      sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)  echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

[ -n "$CP_URL" ] || { echo "missing --cp-url" >&2; exit 2; }
# `:?` rejects unset OR empty — empty would silently produce a broken
# config.iso whose agent fails to register at runtime, with no signal
# from this script.
: "${DD_ITA_API_KEY:?set DD_ITA_API_KEY (non-empty)}"
DD_REPO_PATH="${DD_REPO_PATH:-$HOME/src/dd}"
DD_RELEASE_TAG="${DD_RELEASE_TAG:-latest}"

[ -d "$DD_REPO_PATH/apps/_infra" ] || {
  echo "DD_REPO_PATH=$DD_REPO_PATH does not look like a dd checkout (no apps/_infra)" >&2
  exit 1
}

# Resolve this repo's root so we can find workload.json.tmpl regardless
# of invoking CWD.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
RECORDER_TMPL="$REPO_ROOT/workload.json.tmpl"
[ -r "$RECORDER_TMPL" ] || { echo "missing $RECORDER_TMPL" >&2; exit 1; }

IMG_DIR=/var/lib/libvirt/images
BASE="$IMG_DIR/easyenclave-local.qcow2"
BASE_DOMAIN="easyenclave-local"
NAME=rec
ENV_LABEL=production
RAM_KIB=16777216   # 16 GiB
VCPUS=4
WORKLOAD_DISK_SIZE=160G

[ -r "$BASE" ] || { echo "missing $BASE — rebuild the EE image first" >&2; exit 1; }
virsh dominfo "$BASE_DOMAIN" >/dev/null 2>&1 || {
  echo "base libvirt domain '$BASE_DOMAIN' not defined — bring up dd-local-preview/prod first" >&2
  exit 1
}

# ── helpers (mirrors dd/apps/_infra/local-agents.sh) ──────────────────────

bake() {
  case "$1" in
    *.json.tmpl)
      local vars
      vars=$(grep -oE '\$\{[A-Z_][A-Z0-9_]*\}' "$1" | sort -u | tr -d '\n')
      envsubst "$vars" < "$1" \
        | jq -c 'if .env then .env |= map(select(test("^[^=]+=.+"))) else . end'
      ;;
    *.json)
      jq -c . "$1"
      ;;
    *)
      echo "bake: unknown workload file type: $1" >&2; return 1 ;;
  esac
}

extract_extra_ingress() {
  jq -rs 'map(select(.expose) | "\(.expose.hostname_label):\(.expose.port)") | join(",")'
}

build_config_iso() {
  local out="$IMG_DIR/dd-local-$NAME-config.iso"
  local tmp
  tmp=$(mktemp -d)
  trap "rm -rf $tmp" RETURN

  # Boot chain. Same shape as bot (no GPU, no nv) plus the recorder.
  # The recorder workload comes from THIS repo; the rest from
  # $DD_REPO_PATH/apps/ — read-only.
  local bare_workloads
  bare_workloads=$({
    bake "$DD_REPO_PATH/apps/mount-data/workload.json"
    bake "$DD_REPO_PATH/apps/podman-static/workload.json"
    bake "$DD_REPO_PATH/apps/podman-bootstrap/workload.json"
    bake "$DD_REPO_PATH/apps/cloudflared/workload.json"
    bake "$DD_REPO_PATH/apps/ttyd/workload.json"
    DD_ITA_API_KEY="$DD_ITA_API_KEY" \
      bake "$RECORDER_TMPL"
  })

  local extra_ingress
  extra_ingress=$(echo "$bare_workloads" | extract_extra_ingress)

  local workloads
  workloads=$({
    echo "$bare_workloads"
    DD_CP_URL="$CP_URL" \
      DD_ITA_API_KEY="$DD_ITA_API_KEY" \
      DD_ENV="$ENV_LABEL" \
      DD_VM_NAME="dd-local-$NAME" \
      DD_EXTRA_INGRESS="$extra_ingress" \
      DD_RELEASE_TAG="$DD_RELEASE_TAG" \
      bake "$DD_REPO_PATH/apps/dd-agent/workload.json.tmpl"
  } | jq -cs '.')

  {
    echo "EE_OWNER=devopsdefender"
    echo "EE_BOOT_WORKLOADS=$workloads"
    echo "EE_CAPTURE_SOCKET=/run/ee/capture.sock"
  } > "$tmp/agent.env"

  truncate -s 4M "$out"
  mkfs.ext4 -q -O ^has_journal -d "$tmp" "$out"
  echo "  wrote $out (env=$ENV_LABEL, extra_ingress=$extra_ingress)"
}

build_overlay() {
  local overlay="$IMG_DIR/dd-local-$NAME.qcow2"
  if [ -f "$overlay" ]; then
    echo "  overlay $overlay already exists (reusing)"
    return
  fi
  qemu-img create -q -F qcow2 -b "$BASE" -f qcow2 "$overlay" 20G
  echo "  wrote $overlay (20G sparse, backing $BASE)"
}

build_workload_disk() {
  local disk="$IMG_DIR/dd-local-$NAME-workload.qcow2"
  if [ -f "$disk" ]; then
    echo "  workload disk $disk already exists (reusing)"
    return
  fi
  qemu-img create -q -f qcow2 "$disk" "$WORKLOAD_DISK_SIZE"
  sudo modprobe nbd max_part=8 2>/dev/null || true
  local nbd
  for n in /dev/nbd*; do
    [ -b "$n" ] || continue
    [ -s "/sys/block/$(basename "$n")/pid" ] && continue
    nbd="$n"; break
  done
  [ -n "$nbd" ] || { echo "no free /dev/nbd*" >&2; exit 1; }
  sudo qemu-nbd --connect="$nbd" "$disk"
  for _ in 1 2 3 4 5; do
    if sudo mkfs.ext4 -q -L workload "$nbd" 2>/dev/null; then break; fi
    sleep 1
  done
  sudo qemu-nbd --disconnect "$nbd" >/dev/null
  echo "  wrote $disk ($WORKLOAD_DISK_SIZE ext4, label=workload)"
}

render_domain_xml() {
  local out="/tmp/dd-local-$NAME.xml"
  virsh dumpxml "$BASE_DOMAIN" > "$out"
  sed -i "s|<name>$BASE_DOMAIN</name>|<name>dd-local-$NAME</name>|" "$out"
  sed -i '/<uuid>/d' "$out"
  sed -i '/<mac address=/d' "$out"
  sed -i "s|$IMG_DIR/$BASE_DOMAIN.qcow2|$IMG_DIR/dd-local-$NAME.qcow2|g" "$out"
  sed -i "s|$IMG_DIR/$BASE_DOMAIN-config.iso|$IMG_DIR/dd-local-$NAME-config.iso|g" "$out"

  # Inject /dev/vdc workload disk after the last <disk>.
  python3 - "$out" "$IMG_DIR/dd-local-$NAME-workload.qcow2" <<'PY'
import re, sys
xml_path, disk_path = sys.argv[1], sys.argv[2]
with open(xml_path) as f: x = f.read()
new_disk = (
    f"    <disk type='file' device='disk'>\n"
    f"      <driver name='qemu' type='qcow2'/>\n"
    f"      <source file='{disk_path}'/>\n"
    f"      <target dev='vdc' bus='virtio'/>\n"
    f"    </disk>\n"
)
x = re.sub(r"(</disk>\n)(?=(?:(?!</disk>).)*?</devices>)", r"\1" + new_disk, x, count=1, flags=re.DOTALL)
with open(xml_path, "w") as f: f.write(x)
PY
  sed -i "s|/var/log/ee-local\\.log|/var/log/ee-local-$NAME.log|g" "$out"

  # Sizing.
  sed -i -E "s|<memory unit='KiB'>[0-9]+</memory>|<memory unit='KiB'>$RAM_KIB</memory>|" "$out"
  sed -i -E "s|<currentMemory unit='KiB'>[0-9]+</currentMemory>|<currentMemory unit='KiB'>$RAM_KIB</currentMemory>|" "$out"
  sed -i -E "s|<vcpu placement='static'>[0-9]+</vcpu>|<vcpu placement='static'>$VCPUS</vcpu>|" "$out"

  # Wire QGS for TDX quote generation.
  if grep -q "<launchSecurity type='tdx'/>" "$out"; then
    sed -i "s|<launchSecurity type='tdx'/>|<launchSecurity type='tdx'><quoteGenerationService path='/var/run/tdx-qgs/qgs.socket'/></launchSecurity>|" "$out"
  fi

  # No GPU — strip the hostdev block from the base XML.
  awk 'BEGIN{skip=0}
       /<hostdev /{skip=1}
       !skip{print}
       /<\/hostdev>/{skip=0}' "$out" > "$out.tmp" && mv "$out.tmp" "$out"

  echo "$out"
}

# ── orchestrate ─────────────────────────────────────────────────────────

echo "== dd-local-$NAME → $CP_URL (env=$ENV_LABEL, gpu=no) =="

if [ "$DRY_RUN" = "yes" ]; then
  echo "  dry-run: would build_overlay, build_workload_disk, build_config_iso,"
  echo "           render_domain_xml, virsh define dd-local-$NAME"
  echo "  (no filesystem writes performed)"
  exit 0
fi

build_overlay
build_workload_disk
build_config_iso
xml=$(render_domain_xml)

virsh destroy "dd-local-$NAME" 2>/dev/null || true
virsh undefine "dd-local-$NAME" --managed-save --snapshots-metadata 2>/dev/null || true
virsh define "$xml" >/dev/null
echo "  defined dd-local-$NAME (xml at $xml)"

echo
echo "done. start with:"
echo "  virsh start dd-local-$NAME"
echo
echo "watch registration (Ctrl-] to exit):"
echo "  virsh console dd-local-$NAME"
