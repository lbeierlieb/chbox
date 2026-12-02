# chbox-vfio: the only part of chbox that runs as root, for PCI passthrough.
# run.sh starts it with sudo when the devices aren't ready for an unprivileged
# VM yet:
#
#   chbox-vfio PID MEMLOCK_BYTES ADDRESS...
#
# Binds the devices to vfio-pci, gives their /dev/vfio group nodes to the
# user who ran sudo, and raises PID's (run.sh's) locked-memory limit to at
# least MEMLOCK_BYTES, so the VM can pin its memory for the devices. Prints
# "ready", then waits for its stdin to close, which happens when the VM and
# run.sh are gone, however they end. Then it gives everything back.

die() {
  echo "chbox-vfio: error: $*" >&2
  exit 1
}

[ $# -ge 3 ] || die "usage: chbox-vfio PID MEMLOCK_BYTES ADDRESS..."
uid=${SUDO_UID-}
[[ $uid =~ ^[0-9]+$ && $uid != 0 ]] || die "run this with sudo, as the user who runs the VM"
pid=$1 memlock=$2
shift 2
[[ $pid =~ ^[0-9]+$ ]] && [ "$(stat -c %u "/proc/$pid" 2>/dev/null)" = "$uid" ] ||
  die "process $pid isn't the invoking user's"
[[ $memlock =~ ^[0-9]+$ ]] || die "not a size in bytes: $memlock"
for addr in "$@"; do
  dev=/sys/bus/pci/devices/$addr
  [[ $addr =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || die "not a PCI address: $addr"
  [ -e "$dev" ] || die "no PCI device $addr"
  [[ $(< "$dev/class") != 0x06* ]] || die "$addr is a bridge"
  [ -e "$dev/iommu_group" ] || die "$addr has no IOMMU group"
done

# modprobe is the host's own: it knows where the host's modules are.
PATH=$PATH:/run/current-system/sw/bin:/usr/sbin:/sbin

declare -A driver owner
group_node() {
  echo "/dev/vfio/$(basename "$(readlink "/sys/bus/pci/devices/$1/iommu_group")")"
}
current_driver() {
  if [ -e "/sys/bus/pci/devices/$1/driver" ]; then
    basename "$(readlink "/sys/bus/pci/devices/$1/driver")"
  fi
}

# Best effort: give back what can be given back.
restore() {
  set +e
  local addr node dev
  for node in "${!owner[@]}"; do
    [ ! -e "$node" ] || chown "${owner[$node]}" "$node"
  done
  for addr in "${!driver[@]}"; do
    [ "${driver[$addr]}" != vfio-pci ] || continue
    dev=/sys/bus/pci/devices/$addr
    # Waits for whoever still uses the device to let go of it.
    [ "$(current_driver "$addr")" != vfio-pci ] || echo "$addr" > "$dev/driver/unbind"
    echo > "$dev/driver_override"
    if [ -n "${driver[$addr]}" ]; then
      echo "$addr" > /sys/bus/pci/drivers_probe
      [ "$(current_driver "$addr")" = "${driver[$addr]}" ] ||
        echo "chbox-vfio: warning: could not give $addr back to ${driver[$addr]}" >&2
    fi
  done
}
trap restore EXIT
trap exit TERM HUP
# Ctrl-C is for run.sh: when it exits, stdin closes.
trap '' INT

[ -d /sys/bus/pci/drivers/vfio-pci ] || modprobe vfio-pci || die "could not load vfio-pci"
for addr in "$@"; do
  dev=/sys/bus/pci/devices/$addr
  driver[$addr]=$(current_driver "$addr")
  [ "${driver[$addr]}" != vfio-pci ] || continue
  echo vfio-pci > "$dev/driver_override"
  [ -z "${driver[$addr]}" ] || echo "$addr" > "$dev/driver/unbind"
  echo "$addr" > /sys/bus/pci/drivers_probe
  [ "$(current_driver "$addr")" = vfio-pci ] || die "could not bind $addr to vfio-pci"
done
for addr in "$@"; do
  node=$(group_node "$addr")
  [ -z "${owner[$node]-}" ] || continue
  for _ in $(seq 50); do
    [ -e "$node" ] && break
    sleep 0.05
  done
  [ -e "$node" ] || die "$node did not appear"
  owner[$node]=$(stat -c %u:%g "$node")
  chown "$uid" "$node"
done

read -r soft hard < <(prlimit --pid "$pid" --memlock --noheadings --raw --output SOFT,HARD)
at_least() {
  if [ "$1" = unlimited ] || (($1 >= memlock)); then echo "$1"; else echo "$memlock"; fi
}
prlimit --pid "$pid" --memlock="$(at_least "$soft"):$(at_least "$hard")"

echo ready
# In the background: bash runs the TERM trap during `wait`, not while a
# foreground command runs.
cat <&0 > /dev/null &
wait $! || true
