#!/usr/bin/env bash
set -euo pipefail
umask 077
fail() { echo "Vesta Server: $*" >&2; exit 1; }
unit() {
local admission=
if [[ -n ${updater_trust:-} && -x "$binaries/vesta-updater" ]]; then
 admission='ExecCondition=!/usr/local/lib/vesta/vesta-updater check-agent-start --state-dir /var/lib/vesta-updater'
fi
cat <<EOF
[Unit]
Description=Vesta Server
After=network-online.target
Wants=network-online.target
[Service]
Type=simple
User=vesta
Group=vesta
WorkingDirectory=$root
$admission
ExecStart=/usr/local/lib/vesta/current/vesta-agent host $root/host.toml
Restart=on-failure
RestartSec=3
KillSignal=SIGTERM
KillMode=process
SendSIGKILL=no
TimeoutStopSec=90
UMask=0077
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=$root
# Home and common server locations stay visible; ACLs govern what vesta may read.
ProtectHome=false
PrivateTmp=true
PrivateDevices=true
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true
LockPersonality=true
RestrictRealtime=true
CapabilityBoundingSet=
# First pass: host and games share vesta. Split credentials/accounts in H11.
# No MemoryDenyWriteExecute: Java JIT requires executable memory.
[Install]
WantedBy=multi-user.target
EOF
}
updater_socket_unit() {
cat <<EOF
[Unit]
Description=Vesta Server Updater Socket

[Socket]
ListenStream=/run/vesta-updater/updater.sock
SocketUser=root
SocketGroup=root
SocketMode=0600
DirectoryMode=0750

[Install]
WantedBy=sockets.target
EOF
}
updater_service_unit() {
cat <<EOF
[Unit]
Description=Vesta Server Privileged Updater
After=vesta-updater.socket

[Service]
Type=oneshot
User=root
Group=root
ExecStart=/usr/local/lib/vesta/vesta-updater serve-socket --socket /run/vesta-updater/updater.sock --install-root /usr/local/lib/vesta --state-dir /var/lib/vesta-updater --systemd-unit vesta.service
EOF
}
mode=${1:-}; shift || true
if [[ $mode == resume-decision ]]; then
 if [[ -f $1/host.toml ]]; then echo preserve; else echo create; fi
 exit
fi
if [[ $mode == print-unit ]]; then root=$1; unit; exit; fi
if [[ $mode == print-updater-units ]]; then updater_socket_unit; echo '---'; updater_service_unit; exit; fi
removal=
updater_trust=
updater_layout=
declare -A explicit=()
root=/var/lib/vesta; port=25500; host_name=; source_dir=; local_only=false; start=true; service=true; answers=; yes=false; json=false
if [[ $mode == install ]]; then binaries=${1:?}; shift; fi
import_action=
if [[ $mode == import-root ]]; then
  import_action=${1:-}
  case $import_action in
    add|list|remove) shift;;
    *) fail 'Usage: vesta import-root add <path> | list | remove <path>  [--root /var/lib/vesta] [--yes] [--json]';;
  esac
  if [[ $import_action == add || $import_action == remove ]]; then source_dir=${1:?}; shift; fi
fi

while (($#)); do
 case $1 in
 --keep-data|--remove-data) [[ -z $removal ]] || fail "Choose one data-removal option"; removal=$1; shift;;
 --root) explicit[root]=true; root=${2:?}; shift 2;; --port) explicit[port]=true; port=${2:?}; shift 2;; --server-dir) explicit[server_dir]=true; source_dir=${2:?}; shift 2;;
 --name) [[ $mode == install ]] || fail 'A host name requires an installation'; host_name=${2:?}; shift 2;;
 --local-only) explicit[local_only]=true; local_only=true; shift;; --no-start) start=false; shift;; --no-service) service=false; start=false; shift;;
 --updater-trust-file) [[ $mode == install ]] || fail 'Updater trust requires an installation'; updater_trust=${2:?}; shift 2;;
 --updater-layout) [[ $mode == install ]] || fail 'Updater layout requires an installation'; updater_layout=${2:?}; shift 2;;
 --answers) answers=${2:?}; shift 2;; --yes) yes=true; shift;; --json) json=true; shift;; *) fail "Unknown option $1";;
 esac
done
if [[ $mode == install && $json == true ]]; then
 # Keep the result separate from command diagnostics. The wizard requests the
 # pairing code after a successful apply, through the privileged local CLI.
 exec 3>&1 1>&2
fi
if [[ $mode == import-root || $mode == uninstall ]] && [[ ${explicit[root]:-} != true && -f /usr/local/lib/vesta/data-root ]]; then
 root=$(cat /usr/local/lib/vesta/data-root)
fi
if [[ -n $answers ]]; then
 command -v python3 >/dev/null || fail 'python3 required for JSON answers.'
 # JSON keys match CLI names with underscores. Explicit CLI options take precedence.
 parsed_answers=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); allowed={"root","port","server_dir","local_only","no_start","no_service"}; assert not (d.keys()-allowed), "Unknown answer"; assert all(isinstance(d[k],bool) for k in ("local_only","no_start","no_service") if k in d); assert all(isinstance(d[k],str) for k in ("root","server_dir") if k in d); assert "port" not in d or type(d["port"]) is int; assert all("\n" not in str(v) for v in d.values()); [print(k+"="+(str(v).lower() if isinstance(v,bool) else str(v))) for k,v in d.items()]' "$answers") || fail "Invalid answers file"
 while IFS= read -r line; do
  key=${line%%=*}; value=${line#*=}
  case $key in
  root) [[ ${explicit[root]:-} == true ]] || root=$value;; port) [[ ${explicit[port]:-} == true ]] || port=$value;;
  server_dir) [[ ${explicit[server_dir]:-} == true ]] || source_dir=$value;; local_only) [[ ${explicit[local_only]:-} == true ]] || local_only=$value;;
  no_start) [[ $value != true ]] || start=false;; no_service) [[ $value != true ]] || { service=false; start=false; };;
  esac
 done <<< "$parsed_answers"
fi
[[ $local_only == true || $local_only == false ]] || fail "local_only must be boolean."
[[ $port =~ ^[0-9]{1,5}$ ]] && ((10#$port > 0 && 10#$port < 65536)) || fail 'Port must be 1..65535.'
port=$((10#$port))
# Restrict paths embedded in systemd/TOML/shell wrapper. Spaces are supported in import paths.
[[ $root =~ ^/[a-zA-Z0-9_/-]+$ && $root != / && $root != */../* && $root != */.. && $root != */./* ]] || fail 'Use an absolute data directory containing letters, digits, slash, dash or underscore.'
# Reject links in the data directory chain before provisioning/removing files.
parent=$root
while [[ $parent != / ]]; do [[ ! -L $parent ]] || fail "Symlink data directory refused: $parent"; parent=$(dirname -- "$parent"); done
root=$(realpath -m -- "$root")
[[ $root != / && $root != /usr && $root != /etc && $root != /var && $root != /home && $root != /var/lib && $root != /usr/local && $root != /tmp && $root != /srv ]] || fail 'Unsafe data directory.'
[[ $(id -u) == 0 ]] || fail 'Requires root; run with sudo.'
if [[ $mode == uninstall ]]; then
 [[ $removal == --keep-data || $removal == --remove-data ]] || fail 'Choose uninstall --keep-data or --remove-data explicitly.'
 [[ $(cat /usr/local/lib/vesta/data-root 2>/dev/null) == "$root" ]] || fail 'This directory is not the installed Vesta Server.'
 # Host shutdown leaves live supervisors untouched. Complete the stop before
 # checking ownership, and restore the service if uninstall is refused.
 was_running=false
 if [[ -f /etc/systemd/system/vesta.service && -d /run/systemd/system ]] && systemctl is-active --quiet vesta.service; then
  was_running=true
  systemctl stop vesta.service
 fi
 uninstall_refused() {
  if [[ $was_running == true ]]; then systemctl start vesta.service || true; fi
  fail "$*"
 }
 # Linux comm names are truncated to 15 bytes.
 for process in vesta-agent vesta-superviso; do
  if pgrep -u vesta -x "$process" >/dev/null; then
   uninstall_refused 'Stop all managed servers and manually started Agents before uninstalling.'
  elif [[ $? != 1 ]]; then
   uninstall_refused 'Unable to verify that all Vesta processes have exited.'
  fi
 done
 if [[ -d $root ]]; then
  busy_record=$(find "$root" -type f \( -path '*/supervisor/generation.json' -o -path '*/supervisor/launch-intent.json' \) -print -quit) ||
   uninstall_refused 'Unable to check supervisor records.'
  [[ -z $busy_record ]] || uninstall_refused 'Resolve the recorded game generation in Vesta before uninstalling.'
 fi
 if [[ -f /etc/systemd/system/vesta.service && -d /run/systemd/system ]]; then systemctl disable vesta.service; fi
 rm -f /etc/systemd/system/vesta.service /usr/local/bin/vesta
 rm -rf /usr/local/lib/vesta
 [[ ! -d /run/systemd/system ]] || systemctl daemon-reload
 if [[ $removal == --remove-data ]]; then rm -rf -- "$root"; else echo "Data retained in $root"; fi
 echo 'Vesta Server uninstalled. The vesta account and import ACLs are retained; review them before removing.'
 exit
fi
if [[ $mode == import-root ]]; then
 [[ -f $root/host.toml ]] || fail 'No installed host.toml at this data directory.'
 roots_file=$root/import-roots.json
 if [[ $import_action == list ]]; then
  python3 - "$roots_file" "$json" <<'PY'
import json,sys
from pathlib import Path
p=Path(sys.argv[1]); as_json=sys.argv[2]=='true'
roots=json.loads(p.read_text()) if p.exists() else []
if not isinstance(roots,list): roots=[]
roots=[r for r in roots if isinstance(r,str)]
if as_json:
 print(json.dumps({"roots":[{"path":r} for r in roots]},separators=(',',':')))
elif not roots:
 print('No import folders registered.')
else:
 print('Import folders')
 print()
 for r in roots:
  print(f'  {r}')
PY
  exit
 fi
 # Preserve spelling: the descriptor adapter rejects links and non-normal components.
 [[ -d $source_dir && $source_dir != / ]] || fail 'Choose an existing import directory, not /.'
 if [[ $import_action == remove ]]; then
  python3 - "$roots_file" "$source_dir" <<'PY' || fail 'That path is not a registered import folder.'
import json,sys
from pathlib import Path
p=Path(sys.argv[1]); target=sys.argv[2]
a=json.loads(p.read_text()) if p.exists() else []
sys.exit(0 if isinstance(a,list) and target in a else 1)
PY
  command -v setfacl >/dev/null && command -v getfacl >/dev/null || fail 'Install ACL tools first: sudo apt install acl'
  echo "Will revoke vesta access from: $source_dir"
  if [[ $yes == false && -t 0 ]]; then
   read -r -p 'Revoke these permissions and unregister the folder? [y/N] ' answer
   [[ $answer == y || $answer == Y || $answer == yes ]] || fail 'No permissions changed.'
  fi
  /usr/local/lib/vesta/vesta-setup linux-acl remove "$source_dir" "$roots_file"
  python3 - "$roots_file" "$source_dir" <<'PY'
import json,sys
from pathlib import Path
p=Path(sys.argv[1]); target=sys.argv[2]
sug=Path(sys.argv[1]).parent/'suggested-import.json'
if sug.exists():
 try:
  if json.loads(sug.read_text()).get('path')==target: sug.unlink()
 except Exception: pass
PY
  if [[ $json == true ]]; then
   echo "{\"removed\":\"$source_dir\"}"
  else
   echo "Import root removed: $source_dir"
   echo 'Restarting Vesta Server so the launcher drops this folder.'
  fi
  if [[ -f /etc/systemd/system/vesta.service ]]; then systemctl try-restart vesta.service; fi
  exit
 fi
 # add
 source_overlap=$(realpath -ms -- "$source_dir")
 [[ $source_overlap != / ]] || fail 'Choose an existing import directory, not /.'
 for protected in "$root" /usr/local/lib/vesta; do
  [[ $source_overlap != "$protected" && $source_overlap != "$protected"/* && $protected != "$source_overlap"/* ]] || fail "Import directory overlaps Vesta Server files: $protected"
 done
 command -v setfacl >/dev/null && command -v getfacl >/dev/null || fail 'Install ACL tools first: sudo apt install acl'
 echo "Will grant vesta read/traverse access recursively to: $source_dir"
 echo 'Will grant traverse-only access on each parent. No write access is granted.'
 if [[ $yes == false && -t 0 ]]; then
  read -r -p 'Apply these permissions? [y/N] ' answer
  [[ $answer == y || $answer == Y || $answer == yes ]] || fail 'No permissions changed.'
 fi
 /usr/local/lib/vesta/vesta-setup linux-acl add "$source_dir" "$roots_file"
 python3 - "$root" "$source_dir" <<'PY' || echo 'Import folder registered, but the launcher suggestion could not be saved.' >&2
import json,sys
from pathlib import Path
suggestion=Path(sys.argv[1])/"suggested-import.json"
suggestion.write_text(json.dumps({"path":sys.argv[2]})); suggestion.chmod(0o644)
PY
 if [[ $json == true ]]; then
  echo "{\"added\":\"$source_dir\"}"
 else
  echo "Import root added: $source_dir"
  echo 'Restarting Vesta Server so the launcher can use this folder.'
 fi
 if [[ -f /etc/systemd/system/vesta.service ]]; then systemctl try-restart vesta.service; fi
 exit
fi
[[ $mode == install ]] || fail 'Unknown operation.'
for name in vesta vesta-agent vesta-setup vesta-supervisor; do [[ -f $binaries/$name && -x $binaries/$name ]] || fail "Missing executable $binaries/$name"; done
command -v python3 >/dev/null || fail 'Install python3 first.'
[[ $service == false || -d /run/systemd/system ]] || fail 'systemd is required (or choose --no-service).'
# Never reuse a login account or change an existing unrelated user.
if id vesta >/dev/null 2>&1; then
 [[ $(id -u vesta) != 0 ]] || fail "Refusing privileged vesta account"
 shell=$(getent passwd vesta | cut -d: -f7)
 [[ $shell == */nologin || $shell == */false ]] || fail 'Existing vesta account has a login shell; refusing to reuse it.'
else useradd --system --user-group --home-dir "$root" --shell /usr/sbin/nologin vesta; fi
install -d -m 755 /usr/local/lib/vesta
exec {install_lock}</usr/local/lib/vesta
flock -x "$install_lock"
if [[ -e /usr/local/lib/vesta/data-root ]]; then
 [[ $(cat /usr/local/lib/vesta/data-root) == "$root" ]] || fail 'A different Vesta data directory is installed; uninstall it first.'
fi
install -d -m 750 -o root -g vesta "$root"
install -d -m 700 -o vesta -g vesta "$root/host" "$root/servers" "$root/java"
declare -a stage_dirs=() destinations=() staged=() previous=()
swapped=0; was_active=false; stopped=false; start_attempted=false
remove_install_stages() {
 local directory
 for directory in "${stage_dirs[@]}"; do rm -rf -- "$directory"; done
}
finish_install() {
 local status=$? i recovered=true
 trap - EXIT HUP INT TERM
 if ((status != 0)); then
  if [[ $start_attempted == true ]]; then
   systemctl stop vesta.service || recovered=false
  fi
  for ((i=swapped-1;i>=0;i--)); do
   if [[ -e ${staged[i]} || -L ${staged[i]} ]]; then continue; fi
   if [[ -e ${previous[i]} || -L ${previous[i]} ]]; then
    mv -fT -- "${previous[i]}" "${destinations[i]}" || recovered=false
   else
    rm -f -- "${destinations[i]}" || recovered=false
   fi
  done
  if [[ $service == true ]] && ((swapped > 0)); then
   systemctl daemon-reload || recovered=false
  fi
  if [[ $was_active == true && $stopped == true ]]; then
   systemctl start vesta.service || recovered=false
  fi
 fi
 if [[ $recovered == true ]]; then
  remove_install_stages
 else
  echo "Vesta Server: automatic rollback failed. Recovery files: ${stage_dirs[*]}" >&2
 fi
 exit "$status"
}
trap finish_install EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
stage_file() {
 local stage=$1 destination=$2 name=${2##*/}
 destinations+=("$destination")
 staged+=("$stage/$name")
 previous+=("$stage/$name.old")
 if [[ -e $destination || -L $destination ]]; then
  ln -P -- "$destination" "$stage/$name.old"
 fi
}
lib_stage=$(mktemp -d /usr/local/lib/vesta/.install-XXXXXXXX)
stage_dirs+=("$lib_stage")
bin_stage=$(mktemp -d /usr/local/bin/.vesta-install-XXXXXXXX)
stage_dirs+=("$bin_stage")
if [[ -n $updater_layout || -n $updater_trust ]]; then
 [[ -n $updater_layout && -n $updater_trust ]] || fail 'Verified updater layout and trust must be staged together.'
 [[ ! -e /var/lib/vesta-updater/transaction.json && ! -L /var/lib/vesta-updater/transaction.json ]] ||
  fail 'An updater transaction requires recovery before installing.'
 release_slot=$(readlink -- "$updater_layout/current")
 [[ $release_slot =~ ^releases/[a-zA-Z0-9][a-zA-Z0-9._+-]*$ && -d $updater_layout/$release_slot ]] ||
  fail 'Invalid verified updater release slot.'
 [[ ! -L /usr/local/lib/vesta/releases ]] || fail 'The updater releases directory cannot be a link.'
 install -d -m 755 -o root -g root /usr/local/lib/vesta/releases
 installed_slot=/usr/local/lib/vesta/$release_slot
 if [[ -e $installed_slot || -L $installed_slot ]]; then
  [[ -d $installed_slot && ! -L $installed_slot ]] &&
   [[ -z $(find "$installed_slot" -type l -print -quit) ]] &&
   diff -qr -- "$updater_layout/$release_slot" "$installed_slot" ||
   fail 'Existing updater release differs from the verified package.'
 else
  cp -a -- "$updater_layout/$release_slot" "$lib_stage/prepared-release"
  chmod 755 "$lib_stage/prepared-release"
  mv -T -- "$lib_stage/prepared-release" "$installed_slot"
 fi
 stage_file "$lib_stage" /usr/local/lib/vesta/current.json
 install -m 644 "$updater_layout/current.json" "$lib_stage/current.json"
 stage_file "$lib_stage" /usr/local/lib/vesta/current
 ln -s -- "$release_slot" "$lib_stage/current"
elif [[ -e /usr/local/lib/vesta/current.json || -L /usr/local/lib/vesta/current.json ]]; then
 fail 'A versioned installation requires a verified updater package.'
fi
for name in vesta vesta-agent vesta-setup vesta-supervisor; do
 stage_file "$lib_stage" "/usr/local/lib/vesta/$name"
 install -m 755 -o root -g root "$binaries/$name" "$lib_stage/$name"
done
stage_file "$lib_stage" /usr/local/lib/vesta/data-root
printf '%s\n' "$root" > "$lib_stage/data-root"
# Generate config/identity only once; reruns preserve edits and all host state.
new_host=false
if [[ $(bash -c '[[ -f $1/host.toml ]] && echo preserve || echo create' -- "$root") == create ]]; then
 "$lib_stage/vesta-setup" linux-identity "$root"
 interfaces=$(ip -o -4 addr show scope global | awk '$2 != "lo" {print $2}' | sort -u)
 ROOT=$root PORT=$port HOST_NAME=$host_name LOCAL_ONLY=$local_only INTERFACES=$interfaces python3 - <<'PY'
import json,os
from pathlib import Path
q=json.dumps
r=Path(os.environ['ROOT']); local=os.environ['LOCAL_ONLY']=='true'
c='state = "host"\ncertificate = "certificate.pem"\nprivate-key = "key.pem"\n'
if os.environ['HOST_NAME']:
    c+='name = '+q(os.environ['HOST_NAME'], ensure_ascii=False)+'\n'
c+=f'port = {os.environ["PORT"]}\nlocal-only = {str(local).lower()}\nbind = {q("127.0.0.1" if local else "0.0.0.0")}\n'
c+='discovery-hostname = '+q(__import__('socket').gethostname().split('.')[0]+'.local.')+'\n'
c+='discovery-interfaces = '+q(os.environ['INTERFACES'].split())+'\n'
(r/'host.toml').write_text(c)
PY
 chmod 644 "$root/certificate.pem"; chmod 640 "$root/host.toml" "$root/key.pem"; chown root:vesta "$root/host.toml" "$root/key.pem"
 new_host=true
fi
# Existing configuration wins on rerun; read the two keys this installer writes.
requested_port=$port requested_local_only=$local_only
port=$(sed -n 's/^port *= *\([0-9]\{1,5\}\) *$/\1/p' "$root/host.toml" | tail -n1); port=${port:-25500}
local_only=$(sed -n 's/^local-only *= *\(true\|false\) *$/\1/p' "$root/host.toml" | tail -n1); local_only=${local_only:-false}
if [[ ${explicit[port]:-} == true && $requested_port != "$port" || ${explicit[local_only]:-} == true && $requested_local_only != "$local_only" ]]; then
 echo "NOTE: keeping the existing $root/host.toml (port $port, local-only $local_only). Edit it and run: systemctl restart vesta" >&2
fi
stage_file "$bin_stage" /usr/local/bin/vesta
cat > "$bin_stage/vesta" <<EOF
#!/bin/sh
export VESTA_HOST_STATE='$root/host'
exec /usr/local/lib/vesta/vesta "\$@"
EOF
chmod 755 "$bin_stage/vesta"
if [[ $local_only == false ]]; then
 networks=$(ip -o -4 addr show scope global | awk '$2 != "lo" {print $4}' | python3 -c 'import ipaddress,sys; [print(n) for n in sorted({str(ipaddress.ip_interface(l.strip()).network) for l in sys.stdin if l.strip()})]')
 if command -v ufw >/dev/null && ufw status | grep -q '^Status: active'; then
  # Scope to the directly attached IPv4 networks rather than any source.
  for net in $networks; do
   ufw allow proto tcp from "$net" to any port "$port" comment 'Vesta management'
   ufw allow proto udp from "$net" to any port 5353 comment 'Vesta LAN discovery'
  done
 fi
 if command -v firewall-cmd >/dev/null && firewall-cmd --state >/dev/null 2>&1; then
  for net in $networks; do
   management="rule family=\"ipv4\" source address=\"$net\" port port=\"$port\" protocol=\"tcp\" accept"
   discovery="rule family=\"ipv4\" source address=\"$net\" port port=\"5353\" protocol=\"udp\" accept"
   firewall-cmd --permanent --add-rich-rule="$management"; firewall-cmd --add-rich-rule="$management"
   firewall-cmd --permanent --add-rich-rule="$discovery"; firewall-cmd --add-rich-rule="$discovery"
  done
 fi
fi
if [[ $service == true ]]; then
 unit_stage=$(mktemp -d /etc/systemd/system/.vesta-install-XXXXXXXX)
 stage_dirs+=("$unit_stage")
 stage_file "$unit_stage" /etc/systemd/system/vesta.service
 unit > "$unit_stage/vesta.service"
 chmod 644 "$unit_stage/vesta.service"
 if [[ -x "$binaries/vesta-updater" && -n $updater_trust ]]; then
  stage_file "$bin_stage" /usr/local/lib/vesta/vesta-updater
  cp -- "$binaries/vesta-updater" "$bin_stage/vesta-updater"
  chmod 755 "$bin_stage/vesta-updater"
  stage_file "$unit_stage" /etc/systemd/system/vesta-updater.socket
  updater_socket_unit > "$unit_stage/vesta-updater.socket"
  chmod 644 "$unit_stage/vesta-updater.socket"
  stage_file "$unit_stage" /etc/systemd/system/vesta-updater.service
  updater_service_unit > "$unit_stage/vesta-updater.service"
  chmod 644 "$unit_stage/vesta-updater.service"
 fi
 if systemctl is-active --quiet vesta.service; then
  was_active=true
  stopped=true
  systemctl stop vesta.service
 fi
fi
# Replace files by rename, keeping the old inodes available until the update is ready.
for ((i=0;i<${#destinations[@]};i++)); do
 swapped=$((i+1))
 mv -fT -- "${staged[i]}" "${destinations[i]}"
done
if [[ ! -e /usr/local/lib/vesta/current && ! -L /usr/local/lib/vesta/current ]]; then
 ln -s . /usr/local/lib/vesta/current
fi
if [[ $service == true ]]; then
 systemctl daemon-reload
 if [[ -n $updater_trust && -x "$binaries/vesta-updater" ]]; then
  [[ ! -L /var/lib/vesta-updater ]] || fail 'The updater state directory cannot be a link.'
  install -d -m 2750 -o root -g vesta /var/lib/vesta-updater
 fi
 if [[ $start == true ]]; then
  start_attempted=true
  systemctl start vesta.service
 fi
fi
if [[ $start == true ]]; then
 ready=false
 for ((i=0;i<100;i++)); do
  if status=$(/usr/local/bin/vesta host-status --json 2>/dev/null); then ready=true; break; fi
  sleep .1
 done
 [[ $ready == true ]] || fail 'Local control channel unavailable; inspect journalctl -u vesta.'
 claimed=$(python3 -c 'import json,sys; print(str(json.loads(sys.argv[1])["claimed"]).lower())' "$status")
fi
if [[ $service == true ]]; then systemctl enable --quiet vesta.service; fi
if [[ $service == true && -n $updater_trust && -x "$binaries/vesta-updater" ]]; then
 /usr/local/lib/vesta/vesta-updater provision-trust --descriptor "$updater_trust" --state-dir /var/lib/vesta-updater
 systemctl enable --quiet vesta-updater.socket
 systemctl restart vesta-updater.socket
fi
# The installation is committed. An optional import or setup-code failure can be retried separately.
trap - EXIT HUP INT TERM
remove_install_stages
exec {install_lock}<&-
if [[ -n $source_dir ]]; then /usr/local/bin/vesta import-root add "$source_dir" --root "$root" --yes; fi
if [[ $json == true ]]; then
 installed_name=
 if [[ $new_host == true ]]; then installed_name=$host_name; fi
 state=manual
 if [[ $service == true ]]; then state=at_boot; fi
 if [[ $start == true ]]; then
  state=ready
  if [[ $claimed == true ]]; then state=claimed; fi
 fi
 python3 - "$state" "$root" "$installed_name" "$port" "$local_only" <<'PY' >&3
import json,sys
state,root,name,port,local_only=sys.argv[1:]
print(json.dumps(dict(state=state, root=root, name=name or None, port=int(port), local_only=local_only == 'true')))
PY
 exit
fi
if [[ $start == true ]]; then
 if [[ $claimed == true ]]; then
  echo 'Vesta Server is already claimed. To add another device, run: sudo vesta link'
 else
  if [[ $new_host == true && -n $host_name ]]; then
   printf '%s is ready to connect in Launcher.\n' "$host_name"
  else
   echo "Vesta Server is running on $(hostname -s)."
  fi
  /usr/local/bin/vesta setup-code || fail 'Service could not issue a setup code.'
 fi
else echo "Vesta Server installed. Start with: systemctl start vesta (or runuser -u vesta -- /usr/local/lib/vesta/vesta-agent host $root/host.toml)."; fi
echo 'Game ports need firewall rules when servers are created/imported; allow the selected game TCP port before players connect.'

