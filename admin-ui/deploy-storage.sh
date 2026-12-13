#!/usr/bin/env bash
# Run interactively on node-a. sudo is required for the root-owned remud services.
set -euo pipefail

stage=/home/mgkim/.local/share/remu-admin/staging
remote=mkkim@10.1.0.10
remote_binary=/home/mkkim/remud-storage-candidate
installed=/usr/local/bin/remud
backup=/usr/local/bin/remud.pre-storage
web=/home/mgkim/.local/share/remu-admin/web
admin=/home/mgkim/.local/bin/remu-admin

wait_active() {
  local scope="$1" unit="$2" state
  for _ in {1..20}; do
    state=$(systemctl "$scope" is-active "$unit" || true)
    if [[ "$state" == active ]]; then return 0; fi
    if [[ "$state" == failed ]]; then return 1; fi
    sleep 1
  done
  return 1
}

python3 - <<'PY'
import json, urllib.request
with open('/var/lib/remu/api.token', encoding='utf-8') as file:
    token = file.read().strip()
request = urllib.request.Request(
    'http://127.0.0.1:8080/v1/cluster/status',
    headers={'Authorization': 'Bearer ' + token})
with urllib.request.urlopen(request, timeout=5) as reply:
    status = json.load(reply)
if status.get('active_vms') != 0:
    raise SystemExit('Active VMs exist; stop them before restarting remud.')
if status.get('ready_nodes') != 2:
    raise SystemExit('Both nodes must be ready before deployment.')
print('Preflight: two ready nodes, zero active VMs')
PY

test -x "$stage/remud"
test -x "$stage/remu-admin"
test -f "$stage/web/index.html"
test "$(findmnt -n -o FSTYPE /var/lib/remu/iso)" = ceph
ssh "$remote" 'test "$(findmnt -n -o FSTYPE /var/lib/remu/iso)" = ceph'
ssh "$remote" "test -x $remote_binary"
sha256sum "$stage/remud"
ssh "$remote" "sha256sum $remote_binary"

# Update the remote worker first; the controller remains available during that restart.
ssh -t "$remote" "sudo install -m 0755 $remote_binary $installed.storage-new && sudo cp -p $installed $backup && sudo mv -f $installed.storage-new $installed && { sudo systemctl restart remud.service && sudo systemctl is-active remud.service || { sudo cp -p $backup $installed.storage-new && sudo mv -f $installed.storage-new $installed && sudo systemctl restart remud.service; exit 1; }; }"

sudo install -m 0755 "$stage/remud" "$installed.storage-new"
sudo cp -p "$installed" "$backup"
sudo mv -f "$installed.storage-new" "$installed"
if ! { sudo systemctl restart remud.service && wait_active --system remud.service; }; then
  sudo cp -p "$backup" "$installed.storage-new"
  sudo mv -f "$installed.storage-new" "$installed"
  sudo systemctl restart remud.service
  exit 1
fi

install -m 0755 "$stage/remu-admin" "$admin.storage-new"
mv -f "$admin.storage-new" "$admin"
mkdir -p "$web/assets"
cp -a "$stage/web/assets/." "$web/assets/"
cp -a "$stage/web/index.html" "$web/index.html"
systemctl --user restart remu-admin.service
wait_active --user remu-admin.service

python3 - <<'PY'
import json, time, urllib.request
with open('/var/lib/remu/api.token', encoding='utf-8') as file:
    token = file.read().strip()
base = 'http://127.0.0.1:8080'
for attempt in range(20):
    try:
        request = urllib.request.Request(base + '/v1/cluster/status',
            headers={'Authorization': 'Bearer ' + token})
        with urllib.request.urlopen(request, timeout=5) as reply:
            status = json.load(reply)
        if status.get('ready_nodes') == 2:
            break
    except Exception:
        pass
    time.sleep(2)
else:
    raise SystemExit('Both nodes did not return to ready state.')
for path in ('/v1/storage/raw/node-a', '/v1/storage/raw/node-b',
             '/v1/storage/rbd', '/v1/storage/cephfs', '/v1/storage/iso', '/v1/snapshots'):
    request = urllib.request.Request(base + path,
        headers={'Authorization': 'Bearer ' + token})
    with urllib.request.urlopen(request, timeout=15) as reply:
        data = json.load(reply)
    print(path, len(data), 'items')
print('Storage deployment verified')
PY
