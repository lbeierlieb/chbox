# Boots chbox twice in a fresh directory and checks it (see chbox-test.nix).
# Everything it creates, the home with git config and accounts included, is in
# a temporary directory: it leaves the user's own configuration alone.
#
# chbox runs in tmux, as on a real host. chbox-test types into the VM's
# console and reads the screen.

usage() {
  cat <<EOF
Usage: chbox-test [--pci ADDR] [--no-nested]

  --pci ADDR    also test PCI passthrough, of the device at ADDR (e.g.
                0000:01:00.0). Needs an IOMMU, and sudo for chbox-vfio. The
                device is unbound from its driver while the VM runs.
  --no-nested   boot with NESTED=off, for hosts without nested KVM
EOF
}

pci='' nested=on
while [ $# -gt 0 ]; do
  case $1 in
    --pci) pci=${2:?--pci needs an address}; shift 2 ;;
    --no-nested) nested=off; shift ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

die() {
  echo "chbox-test: $*" >&2
  exit 1
}

[ -w /dev/kvm ] || die "needs KVM: /dev/kvm is missing or not writable"
pci_id='' pci_driver=''
if [ -n "$pci" ]; then
  case $pci in *:*:*) ;; *) pci=0000:$pci ;; esac
  [ -e "/sys/bus/pci/devices/$pci" ] || die "no PCI device $pci"
  pci_id=$(< "/sys/bus/pci/devices/$pci/device")
fi
driver() {
  local link=/sys/bus/pci/devices/$pci/driver
  if [ -e "$link" ]; then basename "$(readlink "$link")"; else echo none; fi
}
[ -z "$pci" ] || pci_driver=$(driver)

# Not in /tmp: the VM mounts the directory at the same path, over its own /tmp.
cache=${XDG_CACHE_HOME:-$HOME/.cache}
mkdir -p "$cache"
work=$(mktemp -d "$cache/chbox-test.XXXXXX")
proj=$work/proj
export HOME=$work/home XDG_CONFIG_HOME=$work/home/.config
mkdir -p "$HOME"
unset TMUX
tmux=(tmux -L chbox-test -f /dev/null)
listeners=()
ok=
cleanup() {
  "${tmux[@]}" kill-server 2>/dev/null || true
  [ ${#listeners[@]} -eq 0 ] || kill "${listeners[@]}" 2>/dev/null || true
  wait 2>/dev/null || true
  if [ -n "$ok" ]; then
    rm -rf "$work"
  else
    echo "chbox-test: kept $work" >&2
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

screen() {
  "${tmux[@]}" capture-pane -p -t chbox 2>/dev/null
}
fail() {
  echo "chbox-test: FAIL: $*" >&2
  if "${tmux[@]}" has-session -t chbox 2>/dev/null; then
    echo "chbox-test: the screen:" >&2
    screen | grep -v '^[[:space:]]*$' | sed 's/^/  | /' >&2
  fi
  exit 1
}
# SECONDS COMMAND...: until it succeeds, false after SECONDS.
wait_until() {
  local deadline=$((SECONDS + $1))
  shift
  until "$@"; do
    ((SECONDS < deadline)) || return 1
    sleep 1
  done
}
on_screen() {
  screen | grep -qF -- "$1"
}
wait_screen() {
  wait_until "${2:-600}" on_screen "$1" || fail "waited for '$1' on the screen"
}
type_in() {
  "${tmux[@]}" send-keys -t chbox "$@"
}

# Starts chbox in tmux, with VAR=VALUE... in its environment; its exit code
# lands in $work/exit-code.
boot() {
  local cmd
  rm -f "$work/exit-code"
  printf -v cmd 'cd %q && env %s chbox; echo $? > %q' "$proj" "${*:-}" "$work/exit-code"
  "${tmux[@]}" new-session -d -s chbox -x 200 -y 50 "$cmd"
}

# SCRIPT NAME ARGS...: runs a check script in the VM's shell, and fails on any
# FAIL.
run_checks() {
  local script=$1 name=$2 results=$proj/$2 cmd
  shift 2
  printf -v cmd '%q ' bash "$script" "$results" "$@"
  type_in "$cmd" Enter
  wait_until 300 grep -qx 'done' "$results" 2>/dev/null || fail "$name: no results"
  cat "$results"
  ! grep -q FAIL "$results" || fail "$name: failed checks"
}

poweroff() {
  type_in vm-poweroff Enter
  wait_until 300 test -s "$work/exit-code" || fail "chbox did not exit"
  "${tmux[@]}" kill-server 2>/dev/null || true
  [ "$(< "$work/exit-code")" = 0 ] || fail "chbox exited with $(< "$work/exit-code")"
}

from_vm() {
  [ "$(bash -c 'exec 3<> /dev/tcp/127.0.0.1/8003 && head -1 <&3' 2>/dev/null)" = from-vm ]
}

echo "chbox-test: setup"
git config --global user.email test@example.com
git init -q "$proj"
git -C "$proj" config user.name 'Test User'
accounts=$XDG_CONFIG_HOME/chbox/accounts
mkdir -p "$accounts/default" "$accounts/work"
(
  umask 077
  echo claude-fake-token > "$accounts/default/claude-token"
  echo anthropic-fake-key-0123456789 > "$accounts/default/anthropic-api-key"
  echo openai-fake-key > "$accounts/default/openai-api-key"
  echo work-token > "$accounts/work/claude-token"
)
conf=$(cd "$proj" && chbox --config-path)
mkdir -p "$(dirname "$conf")"
{
  echo CPUS=2
  echo MEMORY=2G
  echo NESTED=$nested
  echo AGENT=none
  echo FORWARD_TO_VM=8003:7003
  echo FORWARD_TO_HOST=7001
  [ -z "$pci" ] || echo "PCI_DEVICES=$pci"
} > "$conf"
# On the host: one port the VM may reach (forwarded), one it may not, on an
# address of the host's other than loopback.
host_addr=$(ip -4 -o addr show scope global | awk '{ sub("/.*", "", $4); print $4; exit }')
[ -n "$host_addr" ] || die "the host has no global IPv4 address"
socat TCP-LISTEN:7001,bind=127.0.0.1,fork,reuseaddr SYSTEM:'echo from-host' &
listeners+=($!)
socat TCP-LISTEN:7002,fork,reuseaddr SYSTEM:'echo open' &
listeners+=($!)

echo "chbox-test: first boot"
boot
wait_screen "dev@chbox:"
run_checks "$BOOT1" results-1 "$host_addr" ${pci_id:+"$pci_id"}

echo "chbox-test: from the host"
[ "$(stat -c %U "$proj/from-guest")" = "$(id -un)" ] || fail "the guest's file is not ours"
wait_until 30 from_vm || fail "FORWARD_TO_VM"
if out=$(cd "$proj" && chbox 2>&1 < /dev/null); then
  fail "a second chbox in the directory started"
fi
[[ $out == *"already running in this directory"* ]] || fail "a second chbox: $out"
if [ -n "$pci" ]; then
  [ "$(driver)" = vfio-pci ] || fail "the PCI device is on $(driver), not vfio-pci"
fi

echo "chbox-test: vm-poweroff"
poweroff
for lock in "$XDG_CONFIG_HOME"/chbox/state/*.lock; do
  flock -n "$lock" true || fail "$lock is still locked"
done
if [ -n "$pci" ]; then
  [ "$(driver)" = "$pci_driver" ] || fail "the PCI device was not given back to $pci_driver"
fi

echo "chbox-test: second boot"
boot CHBOX_AGENT=claude CHBOX_CLAUDE_PROMPTS=ask CHBOX_CLAUDE_NOTE=off CHBOX_ACCOUNT=work
# The guest's tmux status line, then a shell in a new window.
wait_screen "[main]"
type_in C-b c
wait_screen "dev@chbox:"
run_checks "$BOOT2" results-2
poweroff

ok=1
echo "chbox-test: all checks passed"
