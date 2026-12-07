# chbox-test: boots chbox twice in a fresh directory, as a normal user, and
# checks it from inside and outside (see chbox-test.sh). Runs on any host with
# KVM and a multi-user Nix; the NixOS integration test (test.nix) runs it with
# everything enabled.
#
#  1. AGENT=none: the shares, settings, keys, notes, git identity, Nix, port
#     forwards, the firewall, nested KVM and PCI passthrough (if enabled), as
#     seen from inside; the file ownership, the forward to the VM, the lock and
#     the device's driver, from outside; vm-poweroff.
#  2. AGENT=claude, with other settings and another account: the state from
#     boot 1 is still there, the VM has the other account's keys, and Claude
#     started as configured.
#
# The check scripts are in the store, which the VM shares: chbox-test types
# them into the VM's console, and they write ok/FAIL lines to the shared
# directory.
{
  pkgs,
  chbox,
  # The VM's packages, at the same store paths as in the VM.
  guestPkgs,
}:
let
  # CHECK-NAME COMMAND...: appends an ok line to $results, or a FAIL line with
  # the command's output.
  check = ''
    check() {
      local name=$1 out
      shift
      if out=$("$@" 2>&1); then
        echo "ok $name"
      else
        echo "FAIL $name"
        printf '%s\n' "$out" | sed 's/^/  /'
      fi >> "$results"
    }
    jq=${guestPkgs.jq}/bin/jq
  '';
  # RESULTS HOST-ADDR [PCI-DEVICE-ID]
  boot1 = pkgs.writeShellScript "chbox-test-boot1" ''
    results=$1 host_addr=$2 pci_id=''${3-}
    ${check}
    check "the directory is at its host path" test "$PWD" = "$(dirname "$results")"
    check "the directory is writable" touch from-guest
    check ".git/hooks is read-only, even for root" sh -c '! sudo touch .git/hooks/x'
    check ".git/config is read-only, even for root" sh -c '! sudo sh -c "echo >> .git/config"'
    check "the store is read-only" sh -c '! sudo touch /nix/store/x'
    check "CPUS" test "$(nproc)" = 2
    check "MEMORY" awk '/MemTotal/ { exit !($2 > 1.5e6 && $2 <= 2097152) }' /proc/meminfo
    if grep -qx NESTED=on /run/chbox/settings; then
      check "NESTED" test -c /dev/kvm
    fi
    if [ -n "$pci_id" ]; then
      check "PCI_DEVICES" grep -qx "$pci_id" /sys/bus/pci/devices/*/device
    fi
    check "the settings" grep -qx AGENT=none /run/chbox/settings
    check "the git name, from the repo's config" test "$GIT_AUTHOR_NAME" = "Test User"
    check "the git email, from the global config" test "$GIT_COMMITTER_EMAIL" = test@example.com
    check "Nix, through the host's daemon" nix path-info /run/current-system
    check "claude runs" claude --version
    check "codex runs" codex --version
    check "opencode runs" opencode --version
    check "Claude trusts the directory" \
      $jq -e --arg dir "$PWD" '.projects[$dir].hasTrustDialogAccepted' \
      "$CLAUDE_CONFIG_DIR/.claude.json"
    # As Claude keeps it: the key's last 20 characters.
    check "Claude has the API key approved" \
      $jq -e '.customApiKeyResponses.approved | index("-fake-key-0123456789")' \
      "$CLAUDE_CONFIG_DIR/.claude.json"
    check "Codex is logged in with the key" sh -c 'codex login status 2>&1 | grep -qi "api key"'
    check "Claude's sandbox note" test -s "$CLAUDE_CONFIG_DIR/CLAUDE.md"
    check "Codex's sandbox note" test -s "$CODEX_HOME/AGENTS.md"
    check "opencode's sandbox note" test -s ~/.config/opencode/AGENTS.md
    note=$CLAUDE_CONFIG_DIR/CLAUDE.md
    check "the note has the forward to the VM" \
      grep -qF "port 8003 on the host (127.0.0.1) goes to localhost:7003 here" "$note"
    check "the note has the forward to the host" \
      grep -qF "localhost:7001 here goes to the host's localhost:7001" "$note"
    if [ -n "$pci_id" ]; then
      check "the note has the PCI device" grep -q "^- .*:''${pci_id#0x}), host address" "$note"
    else
      check "the note has no PCI devices" sh -c "! grep -q '^## PCI' '$note'"
    fi
    check "FORWARD_TO_HOST" \
      sh -c 'exec 3<> /dev/tcp/127.0.0.1/7001 && read -r line <&3 && [ "$line" = from-host ]'
    check "the host's other ports are blocked" \
      sh -c "! timeout 5 bash -c 'exec 3<> /dev/tcp/$host_addr/7002'"
    check "the state share is writable" sh -c 'echo boot1 > /var/lib/chbox/marker'
    # For FORWARD_TO_VM, which chbox-test checks from outside.
    setsid ${guestPkgs.socat}/bin/socat TCP-LISTEN:7003,bind=127.0.0.1,fork,reuseaddr \
      SYSTEM:"echo from-vm" < /dev/null > /dev/null 2>&1 &
    echo done >> "$results"
  '';
  # RESULTS
  boot2 = pkgs.writeShellScript "chbox-test-boot2" ''
    results=$1
    ${check}
    check "the state from the first boot is kept" grep -qx boot1 /var/lib/chbox/marker
    # What the login started in the first window (tmux quotes it).
    started() {
      local cmd
      cmd=$(tmux display -p -t main:0 '#{pane_start_command}')
      echo "$cmd"
      [ "$cmd" = "\"$1\"" ]
    }
    check "Claude started, with permission prompts" started "claude; exec bash"
    check "no sandbox note for Claude" test ! -e "$CLAUDE_CONFIG_DIR/CLAUDE.md"
    check "the other account's keys, and only those" sh -c \
      'grep -qx work-token /run/chbox/claude-token && ! ls /run/chbox/*-api-key'
    echo done >> "$results"
  '';
in
pkgs.writeShellApplication {
  name = "chbox-test";
  runtimeInputs = [
    chbox
  ]
  ++ (with pkgs; [
    coreutils
    gawk
    git
    gnugrep
    iproute2
    socat
    tmux
    util-linux
  ]);
  text = ''
    BOOT1=${boot1}
    BOOT2=${boot2}
  ''
  + builtins.readFile ./chbox-test.sh;
}
