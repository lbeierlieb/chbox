# Guest network (guest.nix has the matching static config), on a tap device
# inside pasta's namespace. DNS_FWD is a made-up address that pasta forwards
# to the host's resolver.
GUEST_NET=10.200.0
DNS_FWD=192.0.2.53

# With CHBOX_DRY_RUN set, chbox prints the commands that start or change
# something instead of running them: the settings menu shows them that way.
# They go to the original stdout, whatever the command's own output is
# redirected to.
dry=
# Shell quoting, only where needed.
quote() {
  case $1 in
    "" | *[!A-Za-z0-9_./:=,@%+-]*) printf "'%s'" "${1//\'/\'\\\'\'}" ;;
    *) printf '%s' "$1" ;;
  esac
}
if [ -n "${CHBOX_DRY_RUN-}" ]; then
  dry=1
  exec {dry_out}>&1
fi
run() {
  if [ -n "$dry" ]; then
    # Long commands get a line per option, and a blank line after them.
    local short long arg q
    short=$(quote "$1") long=$short
    shift
    for arg in "$@"; do
      q=$(quote "$arg")
      short+=" $q"
      case $arg in --*) long+=$' \\\n    ' ;; *) long+=" " ;; esac
      long+=$q
    done
    if [ ${#short} -le 100 ]; then echo "$short"; else printf '%s\n\n' "$long"; fi >&"$dry_out"
  else
    "$@"
  fi
}
# The same in the background.
start() {
  if [ -n "$dry" ]; then run "$@"; else "$@" & fi
}
# The same with $1 as the command's input.
feed() {
  local input=$1
  shift
  if [ -n "$dry" ]; then
    printf '%s <<EOF\n%s\nEOF\n' "$(dry_out=1 run "$@")" "$input" >&"$dry_out"
  else
    "$@" <<< "$input"
  fi
}

# Second stage: runs as root of pasta's user+network namespace. Creates the tap
# for the VM, NATs it to pasta's uplink, and firewalls it off from everything
# but the public internet. Then becomes the VM.
if [ "${1-}" = --in-netns ]; then
  run ip tuntap add dev tap0 mode tap
  run ip addr add "$GUEST_NET.1/24" dev tap0
  run ip link set tap0 up
  feed 1 dd of=/proc/sys/net/ipv4/ip_forward status=none
  feed "$(cat <<NFT
table ip chbox {
  set blocked {
    type ipv4_addr; flags interval
    elements = { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16,
                 172.16.0.0/12, 192.168.0.0/16, 224.0.0.0/4, 240.0.0.0/4 }
  }
  # Every address the host has, e.g. a public IP on another interface.
  set host {
    type ipv4_addr
    elements = { $CHBOX_HOST_ADDRS }
  }
  chain input {
    type filter hook input priority 0; policy accept
    iifname "tap0" drop
  }
  chain forward {
    type filter hook forward priority 0; policy drop
    ct state established,related accept
    iifname "tap0" ip daddr $DNS_FWD meta l4proto { tcp, udp } th dport 53 accept
    iifname "tap0" ip daddr @blocked drop
    iifname "tap0" ip daddr @host drop
    iifname "tap0" accept
  }
  chain postrouting {
    type nat hook postrouting priority 100
    oifname != "tap0" masquerade
  }
}
NFT
)" nft -f -

  device_args=()
  # shellcheck disable=SC2086 # space-separated addresses
  for addr in $CHBOX_PCI_DEVICES; do
    device_args+=(path="/sys/bus/pci/devices/$addr/")
  done
  [ ${#device_args[@]} -eq 0 ] || device_args=(--device "${device_args[@]}")

  # Dies with pasta, so the VM never outlives the launcher.
  # shellcheck disable=SC2054 # the commas belong to the options
  vm=(setpriv --pdeathsig KILL cloud-hypervisor
    --kernel "$KERNEL" \
    --initramfs "$INITRD" \
    --cmdline "$CHBOX_CMDLINE" \
    --cpus boot="$CHBOX_CPUS",nested="$CHBOX_NESTED" \
    --memory size="$CHBOX_MEMORY",shared=on \
    --fs tag=nixstore,socket="$CHBOX_RUNDIR/sock/store.sock" tag=repo,socket="$CHBOX_RUNDIR/sock/repo.sock" \
      tag=chbox,socket="$CHBOX_RUNDIR/sock/guest.sock" \
      tag=nixlog,socket="$CHBOX_RUNDIR/sock/log.sock" \
      tag=state,socket="$CHBOX_RUNDIR/sock/state.sock" \
    --net tap=tap0 \
    --vsock cid=3,socket="$CHBOX_RUNDIR/sock/vsock.sock" \
    "${device_args[@]}" \
    --console tty \
    --serial off)
  if [ -n "$dry" ]; then
    run "${vm[@]}"
    exit 0
  fi
  exec "${vm[@]}"
fi

# Canonical path: names the config file. protect() compares realpath output
# against it, and a symlinked $PWD would match nothing.
cd -P .
# The VM mounts it at the same path, which must not collide with the guest's
# own system or with its user's home (/home/dev).
case $PWD in
  / | /home | /home/dev | /tmp | /nix | /nix/* | /run | /run/* | /etc | /etc/* | \
    /proc | /proc/* | /sys | /sys/* | /dev | /dev/* | /boot | /boot/* | /usr | /usr/* | \
    /bin | /bin/* | /sbin | /sbin/* | /lib | /lib/* | /lib64 | /lib64/*)
    echo "chbox: error: the VM can't use $PWD as the boxed directory, it has" >&2
    echo "       its own system there. Run chbox in a project directory." >&2
    exit 1
    ;;
esac
# virtiofsd finds its shared directory in /proc/self/mountinfo, which escapes
# these characters, and it doesn't undo that: it would fail to start.
if [[ $PWD == *[[:space:]\\]* ]]; then
  echo "chbox: error: virtiofsd can't share a directory whose path contains" >&2
  echo "       whitespace or a backslash: $PWD" >&2
  exit 1
fi

# Settings live in chbox-config: per-directory files, the menu, validation.
menu_args=(--first-run) # the menu only the first time in a directory
case ${1-} in
  "") ;;
  -m | --menu) menu_args=() ;;
  -h | --help) exec chbox-config help ;;
  --config-path) exec chbox-config path ;;
  --show-config) exec chbox-config show ;;
  *) echo "chbox: unknown option: $1" >&2; chbox-config help >&2; exit 2 ;;
esac
# A dry run comes from the menu, with the settings it shows.
if [ -z "$dry" ]; then
  menu_rc=0
  CHBOX_LAUNCHER=$0 chbox-config menu "${menu_args[@]}" || menu_rc=$?
  case $menu_rc in
    0) ;;
    3) exit 0 ;; # quit instead of booting
    *) exit "$menu_rc" ;;
  esac
fi
declare -A cfg
settings=$(chbox-config resolve)
while IFS='=' read -r key value; do
  cfg[$key]=$value
done <<< "$settings"
CPUS=${cfg[CPUS]} MEMORY=${cfg[MEMORY]} NESTED=${cfg[NESTED]}
# Each is ADDR/HOSTPORT:VMPORT.
read -ra forward_to_vm <<< "${cfg[FORWARD_TO_VM]}"
read -ra forward_to_host <<< "${cfg[FORWARD_TO_HOST]}"
# Full PCI addresses, checked against the host (empty without an IOMMU).
read -ra pci_devices <<< "${cfg[PCI_DEVICES]}"

# The VM has no Nix store of its own: it works on the host's, through the
# host's daemon (an untrusted client of it, see chbox-relay).
if ! command -v nix > /dev/null || [ ! -S /nix/var/nix/daemon-socket/socket ]; then
  echo "chbox: error: chbox needs a multi-user Nix (with nix-daemon) on the host" >&2
  exit 1
fi
if ! nix --extra-experimental-features nix-command daemon --help 2>&1 | grep -q -- --process-ops; then
  echo "chbox: error: the host's Nix is too old: chbox needs 'nix daemon --process-ops'" >&2
  exit 1
fi

# One VM per directory: two would share the agents' state, and the agents'
# databases can't take writes from two VMs (locks don't reach across them).
# The lock is next to the state, out of the VM's reach, and held by chbox
# and everything it starts until the VM is gone. A dry run only checks it.
statedir=$(chbox-config state-path)
lockfile=$statedir.lock
if [ -z "$dry" ] || [ -e "$lockfile" ]; then
  mkdir -p "$(dirname "$lockfile")"
  exec {lock}<> "$lockfile"
  if ! flock -n "$lock"; then
    echo "chbox: error: chbox is already running in this directory (PID $(< "$lockfile"))" >&2
    exit 1
  fi
  [ -n "$dry" ] || printf '%s\n' "$$" > "$lockfile"
fi

rundir=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/chbox.XXXXXX")
cleanup() {
  # chbox-vfio gives the PCI devices back once nothing has its stdin open.
  if [ -n "${vfio_in-}" ]; then exec {vfio_in}>&-; fi
  # shellcheck disable=SC2046
  kill $(jobs -p) 2>/dev/null || true
  wait 2>/dev/null || true
  if [ -n "${vfio-}" ]; then wait "$vfio" 2>/dev/null || true; fi
  rm -rf "$rundir"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
if [ -n "$dry" ]; then
  echo "# What chbox would run, $rundir being its temporary directory."
fi

# The VM runs from the host's store: keep chbox's closure (with the guest
# system) from the host's garbage collection while it runs. The root is in
# $rundir and goes away with it.
if ! run nix-store --add-root "$rundir/gcroot" --indirect --realise \
  "$(dirname "$(dirname "$(realpath "$0")")")" > /dev/null; then
  echo "chbox: warning: could not protect the VM's files from garbage collection" >&2
fi

# PCI passthrough: the devices must be bound to vfio-pci, their /dev/vfio
# group nodes ours, and the locked-memory limit must cover all of the VM's
# memory (plus a margin), as the devices may access any of it at any time.
# If the host is set up like that, chbox needs no root. Otherwise
# chbox-vfio does it with sudo, and undoes it when the VM is gone.
if [ ${#pci_devices[@]} -gt 0 ]; then
  case $MEMORY in
    *K) unit=$((1 << 10)) ;;
    *M) unit=$((1 << 20)) ;;
    *G) unit=$((1 << 30)) ;;
  esac
  memlock=$((${MEMORY%?} * unit + (256 << 20)))
  memlock_ok() {
    local kib
    kib=$(ulimit -l)
    [ "$kib" = unlimited ] || ((kib * 1024 >= memlock))
  }
  # The hard limit may allow it without root.
  memlock_ok || ulimit -S -l $(((memlock + 1023) / 1024)) 2>/dev/null || true
  rebind=()
  ready=yes
  memlock_ok || ready=
  for addr in "${pci_devices[@]}"; do
    dev=/sys/bus/pci/devices/$addr
    driver="no driver"
    [ ! -e "$dev/driver" ] || driver=$(basename "$(readlink "$dev/driver")")
    if [ "$driver" != vfio-pci ]; then
      rebind+=("chbox: binding ${addr#0000:} to vfio-pci (from $driver) until the VM exits")
      ready=
    fi
    [ -w "/dev/vfio/$(basename "$(readlink "$dev/iommu_group")")" ] || ready=
  done
  if [ -z "$ready" ]; then
    echo "chbox: PCI passthrough needs root (sudo) to set up the devices and memory limit"
    for line in "${rebind[@]}"; do echo "$line"; done
    helper=(sudo "$VFIO_HELPER" "$$" "$memlock" "${pci_devices[@]}")
    if [ -n "$dry" ]; then
      run "${helper[@]}"
    else
      # Children inherit the pipe to its stdin: it only closes, and the helper
      # only gives the devices back, once all of them (the VM above all) are gone.
      exec {vfio_in}> >(exec "${helper[@]}" > "$rundir/vfio-ready")
      vfio=$!
      until [ -s "$rundir/vfio-ready" ]; do
        kill -0 "$vfio" 2>/dev/null || exit 1
        sleep 0.05
      done
    fi
  fi
fi

# virtiofsd stays outside pasta's namespace: as namespace root it would try to
# switch credentials. Its sockets are plain files, reachable from inside.
# Without root it can't use its own sandbox, so each one runs in bubblewrap and
# only sees what it serves, plus /nix/store (its own program), /proc (it reopens
# files via /proc/self/fd) and the socket directory.
mkdir "$rundir/sock"
# Starts its command in the background, jailed.
jail() {
  start setpriv --pdeathsig KILL bwrap --unshare-all --die-with-parent --new-session \
    --ro-bind /nix/store /nix/store --proc /proc --dev /dev \
    --bind "$rundir/sock" "$rundir/sock" "$@"
}

# In the jail's user namespace root-owned files appear as nobody (65534); the
# guest should see them as root again.
jail -- virtiofsd \
  --socket-path="$rundir/sock/store.sock" \
  --shared-dir=/nix/store \
  --readonly \
  --cache=always \
  --translate-uid=map:0:65534:1 \
  --translate-gid=map:0:65534:1 \
  --sandbox=none \
  --log-level=error

# The host's build logs, for `nix log` in the VM. There may be none yet.
logdir=/nix/var/log/nix
[ -d "$logdir" ] || logdir=$(mkdir "$rundir/no-logs" && echo "$rundir/no-logs")
jail --ro-bind "$logdir" "$logdir" -- virtiofsd \
  --socket-path="$rundir/sock/log.sock" \
  --shared-dir="$logdir" \
  --readonly \
  --translate-uid=map:0:65534:1 \
  --translate-gid=map:0:65534:1 \
  --sandbox=none \
  --log-level=error

# Git files that make the host run code later (hooks, config and the files it
# includes) are read-only for the guest, even for root in it: the repo's
# virtiofsd runs in a bubblewrap mount namespace where they are read-only bind
# mounts. Their parent directories (e.g. .git) are bind mounts of themselves,
# so they can't be renamed away and replaced either.
bwrap_args=()
declare -A bound
protect() {
  local path rest dir
  path=$(realpath -m "$1")
  case $path in "$PWD"/*) ;; *) return 0 ;; esac
  [ -e "$path" ] || return 0
  rest=${path#"$PWD"/} dir=$PWD
  while [[ $rest == */* ]]; do
    dir+=/${rest%%/*} rest=${rest#*/}
    if [ -z "${bound[$dir]-}" ]; then
      bwrap_args+=(--bind "$dir" "$dir")
      bound[$dir]=1
    fi
  done
  bwrap_args+=(--ro-bind "$path" "$path")
}
if [ -d .git ]; then
  run mkdir -p .git/hooks
  protect .git/hooks
  protect .git/config
  protect .git/config.worktree
  # Relative include paths are relative to the including file, i.e. .git/.
  while read -r _ inc; do
    case $inc in /*) ;; *) inc=.git/$inc ;; esac
    protect "$inc"
  done < <(git config --file .git/config --get-regexp '^include(if\..*)?\.path$' || true)
  # A hooksPath inside the worktree (.githooks/, .husky/...) holds tracked hooks.
  if hooks_path=$(git config --get core.hooksPath); then
    case $hooks_path in /*) ;; *) hooks_path=$PWD/$hooks_path ;; esac
    case $(realpath -m "$hooks_path") in "$PWD"/*) run mkdir -p "$hooks_path" ;; esac
    protect "$hooks_path"
  fi
  # Submodules keep their own hooks and config under .git/modules.
  while IFS= read -r -d '' f; do
    protect "$f"
  done < <(find "$PWD/.git/modules" \( -type d -name hooks -prune -print0 \) \
             -o \( -type f -name config -print0 \) 2>/dev/null || true)
fi

# The guest user dev (1000:100) appears as the invoking host user, both ways.
jail --bind "$PWD" "$PWD" "${bwrap_args[@]}" -- virtiofsd \
  --socket-path="$rundir/sock/repo.sock" \
  --shared-dir="$PWD" \
  --translate-uid="map:1000:$(id -u):1" \
  --translate-gid="map:100:$(id -g):1" \
  --sandbox=none \
  --log-level=error

# The agents' state for this directory (logins, sessions, their settings),
# read-write at /var/lib/chbox, kept across boots. Only this directory's: a
# VM can't touch another project's.
run mkdir -p -m 700 "$statedir"
run mkdir -p "$statedir"/{claude,codex,opencode/{config,share,state}}
jail --bind "$statedir" "$statedir" -- virtiofsd \
  --socket-path="$rundir/sock/state.sock" \
  --shared-dir="$statedir" \
  --translate-uid="map:1000:$(id -u):1" \
  --translate-gid="map:100:$(id -g):1" \
  --sandbox=none \
  --log-level=error

# Per-launch data for the guest (settings with the git identity, keys),
# read-only at /run/chbox. Lives in $rundir, which only the invoking user
# can read.
mkdir -m 700 "$rundir/guest"
printf '%s\n' "$settings" > "$rundir/guest/settings"
# The agents' keys, from the directory's account (set in the menu); none
# means no keys.
keydir=
if [ "${cfg[ACCOUNT]}" != none ]; then
  keydir=${XDG_CONFIG_HOME:-$HOME/.config}/chbox/accounts/${cfg[ACCOUNT]}
fi
read_key() {
  [ -n "$keydir" ] && [ -s "$keydir/$1" ] || return 0
  if [ -n "$(find "$keydir/$1" -perm /077)" ]; then
    echo "chbox: warning: $keydir/$1 is accessible by other users, chmod 600 it" >&2
  fi
  cat "$keydir/$1"
}
for key in anthropic-api-key openai-api-key; do
  value=$(read_key "$key")
  [ -z "$value" ] || (umask 077; printf '%s\n' "$value" > "$rundir/guest/$key")
done
token=$(read_key claude-token)
# A token from the environment, if the account has nothing for Claude.
if [ -z "$token" ] && [ -n "$keydir" ] && [ ! -s "$rundir/guest/anthropic-api-key" ]; then
  token=${CLAUDE_CODE_OAUTH_TOKEN-}
fi
# First run with Claude and no key for it in the account: create a
# long-lived token on the host and keep it there for next time.
claude_needs_login=
if [ -z "$token" ] && [ -n "$keydir" ] && [ "${cfg[AGENT]}" = claude ] &&
  [ ! -s "$rundir/guest/anthropic-api-key" ]; then
  claude_needs_login=1
fi
if [ -n "$claude_needs_login" ] && [ -t 0 ] && [ -z "$dry" ]; then
  # Ask first: setup-token's login screen is hard to back out of.
  read -rp "chbox: no Claude token in the account ${cfg[ACCOUNT]} yet. Create one now with 'claude setup-token'? [Y/n] " answer
  if [[ ! $answer =~ ^[Nn] ]] && claude setup-token; then
    read -rsp "chbox: paste the token shown above (empty to skip): " token
    echo >&2
    if [ -n "$token" ]; then
      (umask 077; mkdir -p "$keydir"; printf '%s\n' "$token" > "$keydir/claude-token")
      echo "chbox: saved to $keydir/claude-token" >&2
    fi
  fi
fi
if [ -n "$token" ]; then
  (umask 077; printf '%s\n' "$token" > "$rundir/guest/claude-token")
elif [ -n "$claude_needs_login" ]; then
  echo "chbox: no Claude token, Claude will ask you to log in in the VM (once per" >&2
  echo "       directory). To skip that, set a 'claude setup-token' token or an API" >&2
  echo "       key in the menu (chbox -m, Claude Code)." >&2
fi
printf '%s\n' "$PWD" > "$rundir/guest/repo-path"
# For the guest's relays: the VM ports vsock connections go to, and per
# forward to the host, the VM port to listen on and the host port.
for f in "${forward_to_vm[@]}"; do
  echo "${f##*:}"
done > "$rundir/guest/forward-to-vm"
for f in "${forward_to_host[@]}"; do
  ports=${f#*/}
  echo "${ports##*:} ${ports%%:*}"
done > "$rundir/guest/forward-to-host"

jail --ro-bind "$rundir/guest" "$rundir/guest" -- virtiofsd \
  --socket-path="$rundir/sock/guest.sock" \
  --shared-dir="$rundir/guest" \
  --readonly \
  --translate-uid="map:1000:$(id -u):1" \
  --translate-gid="map:100:$(id -g):1" \
  --sandbox=none \
  --log-level=error

for sock in store log repo state guest; do
  [ -z "$dry" ] || break
  for _ in $(seq 100); do
    [ -S "$rundir/sock/$sock.sock" ] && break
    sleep 0.05
  done
done

# Tell the guest's getty on hvc0 which terminal the host is rendering with.
# (Size and resizes reach the guest through the virtio console itself.)
cmdline="init=$TOPLEVEL/init $(cat "$TOPLEVEL/kernel-params")"
cmdline+=" systemd.tty.term.hvc0=${TERM:-xterm-256color}"

host_addrs=$(ip -4 -o addr show | awk '{ sub("/.*", "", $4); print $4 }' | paste -sd,)
# The guest's Nix daemon socket and the port forwards don't touch the network:
# they go over vsock, through cloud-hypervisor's socket on the host to
# chbox-relay. It says "ready" once it listens everywhere, or exits with the
# reason.
relay_args=(nix-daemon)
for f in "${forward_to_vm[@]}"; do relay_args+=(to-vm "$f"); done
for f in "${forward_to_host[@]}"; do relay_args+=(to-host "$f"); done
start setpriv --pdeathsig KILL chbox-relay "$rundir/sock/vsock.sock" "${relay_args[@]}" \
  > "$rundir/relay-ready"
relay=${!-}
until [ -n "$dry" ] || [ -s "$rundir/relay-ready" ]; do
  kill -0 "$relay" 2>/dev/null || exit 1
  sleep 0.02
done

nested=
[ "$NESTED" = on ] || nested=", no nested VMs"
if [ -z "$dry" ]; then
  echo "chbox: booting VM ($CPUS CPUs, $MEMORY$nested), shut down with: vm-poweroff"
fi
for f in "${forward_to_vm[@]}"; do
  addr=${f%%/*} ports=${f#*/}
  [ "$addr" != 127.0.0.1 ] || addr=localhost
  echo "chbox: forwarding $addr:${ports%%:*} to port ${ports##*:} in the VM"
done
for f in "${forward_to_host[@]}"; do
  ports=${f#*/}
  echo "chbox: forwarding port ${ports##*:} in the VM to localhost:${ports%%:*}"
done
for addr in "${pci_devices[@]}"; do
  echo "chbox: passing through PCI device ${addr#0000:}"
done
# IPv4 only; pasta forwards no ports and nothing maps to the host. Port
# forwards go over vsock (above).
# Run as a job and wait: bash only handles signals (and so cleans up) between
# commands, and a foreground child would block that. Without job control a
# job's stdin would be /dev/null, so hand it the terminal explicitly.
netns_env=(CHBOX_CPUS="$CPUS" CHBOX_MEMORY="$MEMORY" CHBOX_NESTED="$NESTED"
  CHBOX_PCI_DEVICES="${pci_devices[*]}" CHBOX_RUNDIR="$rundir"
  CHBOX_CMDLINE="$cmdline" CHBOX_HOST_ADDRS="$host_addrs")
pasta=(setpriv --pdeathsig KILL pasta --quiet --foreground --config-net -4
  --map-host-loopback none --dns-forward "$DNS_FWD"
  -t none -u none -T none -U none
  -- "$0" --in-netns)
if [ -n "$dry" ]; then
  run env "${netns_env[@]}" "${pasta[@]}"
  echo "# Then, in pasta's namespace ($0 --in-netns):"
  env "${netns_env[@]}" CHBOX_DRY_RUN=1 "$0" --in-netns
  exit 0
fi
env "${netns_env[@]}" "${pasta[@]}" <&0 &
wait $!
