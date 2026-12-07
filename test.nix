# The integration test: chbox in a NixOS test VM, booting its own VM with
# cloud-hypervisor on nested KVM. One test, two boots of the same directory:
#
#  1. AGENT=none: the shares, settings, keys, notes, git identity, Nix, port
#     forwards, the firewall and PCI passthrough (of a NIC QEMU emulates), as
#     seen from inside; the file ownership, the forward to the VM, the lock and
#     the device's driver, from outside; vm-poweroff.
#  2. AGENT=claude, with other settings and another account: the state from
#     boot 1 is still there, the VM has the other account's keys, and Claude
#     started as configured.
#
# chbox runs in tmux as a normal user, as on a real host. The test types into
# the VM's console; scripts in the store (which the VM shares) do the checks
# inside and write ok/FAIL lines to the shared directory.
{
  pkgs,
  chbox,
  # The VM's packages, at the same store paths as in the VM.
  guestPkgs,
}:
let
  proj = "/home/alice/proj";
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
  boot1 = pkgs.writeShellScript "chbox-test-boot1" ''
    results=$1
    ${check}
    check "the directory is at its host path" test "$PWD" = ${proj}
    check "the directory is writable" touch from-guest
    check ".git/hooks is read-only, even for root" sh -c '! sudo touch .git/hooks/x'
    check ".git/config is read-only, even for root" sh -c '! sudo sh -c "echo >> .git/config"'
    check "the store is read-only" sh -c '! sudo touch /nix/store/x'
    check "CPUS" test "$(nproc)" = 2
    check "MEMORY" awk '/MemTotal/ { exit !($2 > 1.5e6 && $2 <= 2097152) }' /proc/meminfo
    check "NESTED" test -c /dev/kvm
    check "PCI_DEVICES" grep -qx 0x10d3 /sys/bus/pci/devices/*/device
    check "the settings" grep -qx AGENT=none /run/chbox/settings
    check "the git name, from the repo's config" test "$GIT_AUTHOR_NAME" = "Test User"
    check "the git email, from the global config" test "$GIT_COMMITTER_EMAIL" = test@example.com
    check "Nix, through the host's daemon" nix path-info /run/current-system
    check "claude runs" claude --version
    check "codex runs" codex --version
    check "opencode runs" opencode --version
    check "Claude trusts the directory" \
      $jq -e '.projects["${proj}"].hasTrustDialogAccepted' "$CLAUDE_CONFIG_DIR/.claude.json"
    # As Claude keeps it: the key's last 20 characters.
    check "Claude has the API key approved" \
      $jq -e '.customApiKeyResponses.approved | index("-fake-key-0123456789")' \
      "$CLAUDE_CONFIG_DIR/.claude.json"
    check "Codex is logged in with the key" sh -c 'codex login status 2>&1 | grep -qi "api key"'
    check "Claude's sandbox note" test -s "$CLAUDE_CONFIG_DIR/CLAUDE.md"
    check "Codex's sandbox note" test -s "$CODEX_HOME/AGENTS.md"
    check "opencode's sandbox note" test -s ~/.config/opencode/AGENTS.md
    check "FORWARD_TO_HOST" \
      sh -c 'exec 3<> /dev/tcp/127.0.0.1/7001 && read -r line <&3 && [ "$line" = from-host ]'
    check "the host's other ports are blocked" \
      sh -c '! timeout 5 bash -c "exec 3<> /dev/tcp/192.168.1.1/7002"'
    check "the state share is writable" sh -c 'echo boot1 > /var/lib/chbox/marker'
    # For FORWARD_TO_VM, which the test checks from outside.
    setsid ${guestPkgs.socat}/bin/socat TCP-LISTEN:7003,bind=127.0.0.1,fork,reuseaddr \
      SYSTEM:"echo from-vm" < /dev/null > /dev/null 2>&1 &
    echo done >> "$results"
  '';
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
pkgs.testers.runNixOSTest {
  name = "chbox";
  nodes.machine = {
    virtualisation = {
      memorySize = 6144;
      cores = 4;
      # PCI passthrough: an IOMMU, and a device of its own (an Intel NIC)
      # behind a root port, so it's alone in its IOMMU group.
      qemu.options = [
        "-machine q35,kernel-irqchip=split"
        "-device intel-iommu,intremap=on"
        "-device pcie-root-port,id=passthrough,chassis=1"
        "-device e1000e,bus=passthrough"
      ];
    };
    boot.kernelParams = [ "intel_iommu=on" ];
    # pasta needs a default route to take its addresses from.
    networking.defaultGateway = {
      address = "192.168.1.254";
      interface = "eth1";
    };
    security.sudo.wheelNeedsPassword = false;
    users.users.alice = {
      isNormalUser = true;
      # chbox runs chbox-vfio with sudo, for PCI passthrough.
      extraGroups = [
        "kvm"
        "wheel"
      ];
    };
    environment.systemPackages = [
      chbox
      pkgs.tmux
      pkgs.socat
      pkgs.git
    ];
    # Not referenced by the system otherwise.
    system.extraDependencies = [
      boot1
      boot2
    ];
  };

  testScript = ''
    import shlex
    from datetime import timedelta

    def alice(cmd):
        return machine.succeed(f"su - alice -c {shlex.quote(cmd)}")

    def wait_screen(text, timeout=timedelta(minutes=10)):
        machine.wait_until_succeeds(
            "su - alice -c 'tmux capture-pane -p -t chbox' | grep -qF " + shlex.quote(text),
            timeout=timeout,
        )

    def type_in(*keys):
        alice("tmux send-keys -t chbox " + " ".join(shlex.quote(k) for k in keys))

    # Starts chbox in tmux; its exit code lands in ~/exit-code.
    def boot(env=""):
        alice("rm -f ~/exit-code")
        cmd = f"cd ${proj} && {env} chbox; echo $? > ~/exit-code"
        alice(f"tmux new-session -d -s chbox -x 200 -y 50 {shlex.quote(cmd)}")

    # Runs a check script in the VM's shell, and fails on any FAIL.
    def run_checks(script, name):
        type_in(f"bash {script} ${proj}/{name}", "Enter")
        machine.wait_until_succeeds(f"grep -qx done ${proj}/{name}", timeout=timedelta(minutes=5))
        results = machine.succeed(f"cat ${proj}/{name}")
        print(results)
        assert "FAIL" not in results, f"{name}: failed checks"

    def poweroff():
        type_in("vm-poweroff", "Enter")
        machine.wait_for_file("/home/alice/exit-code", timeout=timedelta(minutes=5))
        machine.succeed("su - alice -c 'tmux kill-server' || true")
        assert alice("cat ~/exit-code").strip() == "0", "chbox exited with an error"

    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -c /dev/kvm")

    # The device for PCI passthrough, and the driver it has.
    nic = machine.succeed("grep -l 0x10d3 /sys/bus/pci/devices/*/device").split("/")[-2]
    def nic_driver():
        return machine.succeed(f"basename $(readlink /sys/bus/pci/devices/{nic}/driver)").strip()
    assert nic_driver() == "e1000e", nic_driver()

    with subtest("setup"):
        alice("""
          git config --global user.email test@example.com
          git init -q ${proj} && cd ${proj} && git config user.name 'Test User'
          mkdir -p ~/.config/chbox/accounts/default && cd ~/.config/chbox/accounts
          (umask 077
           echo claude-fake-token > default/claude-token
           echo anthropic-fake-key-0123456789 > default/anthropic-api-key
           echo openai-fake-key > default/openai-api-key
           mkdir work && echo work-token > work/claude-token)
        """)
        conf = alice("cd ${proj} && chbox --config-path").strip()
        settings = [
            "CPUS=2",
            "MEMORY=2G",
            "NESTED=on",
            "AGENT=none",
            "FORWARD_TO_VM=8003:7003",
            "FORWARD_TO_HOST=7001",
            f"PCI_DEVICES={nic}",
        ]
        alice(f"mkdir -p $(dirname {conf}) && printf '%s\\n' {' '.join(settings)} > {conf}")
        # On the host: one port the VM may reach (forwarded), one it may not.
        socat = "systemd-run -p User=alice ${pkgs.socat}/bin/socat"
        machine.succeed(
            f"{socat} TCP-LISTEN:7001,bind=127.0.0.1,fork,reuseaddr SYSTEM:'echo from-host'",
            f"{socat} TCP-LISTEN:7002,fork,reuseaddr SYSTEM:'echo open'",
        )

    with subtest("first boot"):
        boot()
        wait_screen("dev@chbox:")
        run_checks("${boot1}", "results-1")

    with subtest("from the host"):
        machine.succeed("test $(stat -c %U ${proj}/from-guest) = alice")
        machine.wait_until_succeeds(
            "su - alice -c 'exec 3<> /dev/tcp/127.0.0.1/8003 && head -1 <&3' | grep -qx from-vm",
            timeout=timedelta(seconds=30),
        )
        out = machine.fail("su - alice -c 'cd ${proj} && chbox' 2>&1")
        assert "already running in this directory" in out, out
        assert nic_driver() == "vfio-pci", nic_driver()

    with subtest("vm-poweroff"):
        poweroff()
        alice("flock -n ~/.config/chbox/state/*.lock true")
        assert nic_driver() == "e1000e", "the PCI device was not given back"

    with subtest("second boot"):
        boot("CHBOX_AGENT=claude CHBOX_CLAUDE_PROMPTS=ask CHBOX_CLAUDE_NOTE=off CHBOX_ACCOUNT=work")
        # The guest's tmux status line, then a shell in a new window.
        wait_screen("[main]")
        type_in("C-b", "c")
        wait_screen("dev@chbox:")
        run_checks("${boot2}", "results-2")
        poweroff()
  '';
}
