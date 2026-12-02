{
  lib,
  pkgs,
  modulesPath,
  ...
}:
let
  # Merged into Claude's persistent files on every boot. The login adds the
  # boxed directory, whose path is only known then, as a trusted project.
  claudeJson = pkgs.writeText "claude.json" (
    builtins.toJSON {
      hasCompletedOnboarding = true;
      bypassPermissionsModeAccepted = true;
      projects = { };
    }
  );
  claudeSettings = pkgs.writeText "claude-settings.json" (
    builtins.toJSON {
      skipDangerousModePermissionPrompt = true;
    }
  );
  # What the agents should know about this VM, as their user-level
  # instructions (CLAUDE.md for Claude, AGENTS.md for Codex and opencode).
  sandboxNote = pkgs.writeText "chbox.md" ''
    # Running in chbox

    You run in a chbox VM, sandboxed from the host.

    ## Nix
    - This VM has no Nix store of its own: /nix/store is the host's (read-only) and
      every Nix command uses the host's daemon, as an untrusted user. Builds run on
      the host and their results appear here right away. NixOS integration tests run
      on the host's KVM.
    - Build logs: `nix build -L` while building, `nix log <drv>` afterwards.
    - A failing NixOS test keeps nothing. To get its log, screenshots and files the
      test script copied out, build a variant that always succeeds:
      ```nix
      pkgs.runCommand "''${test.name}-debug" { requiredSystemFeatures = [ "kvm" "nixos-test" ]; } '''
        mkdir -p $out
        ''${test.driver}/bin/nixos-test-driver -o $out > $out/log 2>&1 || echo $? > $out/failed
      '''
      ```
    - `driverInteractive` runs the test VMs inside this VM: fine for simple tests,
      impractical for tests that use virtualisation themselves.
    - Don't collect garbage (`nix-collect-garbage`, `nix store gc`, `nix-store
      --delete`): it would delete unused paths from the host's store.
  '';
in
{
  imports = [ (modulesPath + "/profiles/minimal.nix") ];

  system.stateVersion = "26.05";
  networking.hostName = "chbox";

  # Direct kernel boot: no bootloader, no disk.
  boot.loader.grub.enable = false;
  boot.initrd.availableKernelModules = [
    "virtio_pci"
    "virtiofs"
  ];
  boot.initrd.kernelModules = [ "virtio_console" ];
  boot.kernelParams = [
    "console=hvc0"
    "quiet"
    "udev.log_level=3"
    "systemd.show_status=true"
  ];
  boot.consoleLogLevel = 3;

  fileSystems."/" = {
    device = "none";
    fsType = "tmpfs";
    options = [ "mode=755" ];
  };
  # The host's Nix store, read-only. The VM builds nothing itself: its Nix
  # works on the host's store through the host's daemon (see below), and what
  # that adds appears here right away.
  fileSystems."/nix/store" = {
    device = "nixstore";
    fsType = "virtiofs";
    options = [ "ro" ];
    neededForBoot = true;
  };
  # The host's build logs, where `nix log` looks for them.
  fileSystems."/nix/var/log/nix" = {
    device = "nixlog";
    fsType = "virtiofs";
    options = [ "ro" ];
  };
  # The boxed directory, at the same path as on the host (run.sh passes it in
  # /run/chbox/repo-path), so paths match on both sides. Mounted before the
  # console login, which starts in it.
  systemd.services.chbox-mount-repo = {
    wantedBy = [ "multi-user.target" ];
    wants = [ "getty-pre.target" ];
    before = [ "getty-pre.target" ];
    requires = [ "run-chbox.mount" ];
    after = [ "run-chbox.mount" ];
    path = [ pkgs.util-linux ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
    };
    script = ''
      repo=$(< /run/chbox/repo-path)
      mkdir -p "$repo"
      mount -t virtiofs repo "$repo"
    '';
  };
  # The agents' state for the boxed directory, kept on the host across boots:
  # a subdirectory per agent, where it keeps logins, sessions and settings.
  fileSystems."/var/lib/chbox" = {
    device = "state";
    fsType = "virtiofs";
  };
  # opencode has no such variable: the login links its directories there.
  environment.variables = {
    CLAUDE_CONFIG_DIR = "/var/lib/chbox/claude";
    CODEX_HOME = "/var/lib/chbox/codex";
  };

  # Per-launch data from run.sh: agent, claude-token, git-name, git-email,
  # repo-path and the port forwards.
  fileSystems."/run/chbox" = {
    device = "chbox";
    fsType = "virtiofs";
    options = [ "ro" ];
  };

  # Static addressing on the tap that run.sh sets up; filtering happens there,
  # outside the VM.
  networking.useDHCP = false;
  networking.useNetworkd = true;
  networking.firewall.enable = false;
  networking.nameservers = [ "192.0.2.53" ];
  networking.enableIPv6 = false; # the namespace is IPv4-only (pasta -4)
  systemd.network.networks."10-uplink" = {
    matchConfig.Type = "ether";
    address = [ "10.200.0.2/24" ];
    gateway = [ "10.200.0.1" ];
  };

  # Port forwards from the host (FORWARD_TO_VM) arrive over vsock, not the
  # network: chbox-relay on the host connects to vsock port 65536 + VM port
  # (unprivileged, whatever the VM port), and this hands that on to 127.0.0.1.
  boot.kernelModules = [ "vmw_vsock_virtio_transport" ];
  systemd.services.chbox-forward-to-vm = {
    wantedBy = [ "multi-user.target" ];
    requires = [ "run-chbox.mount" ];
    after = [ "run-chbox.mount" ];
    path = [ pkgs.socat ];
    # /run/chbox is only readable for dev.
    serviceConfig.User = "dev";
    script = ''
      for port in $(< /run/chbox/forward-to-vm); do
        socat VSOCK-LISTEN:$((65536 + port)),fork,reuseaddr TCP:127.0.0.1:"$port" &
      done
      wait
    '';
  };
  # Forwards to the host (FORWARD_TO_HOST), the other way round: listen on
  # 127.0.0.1:VMPORT, connect to the host (vsock CID 2) on 65536 + HOSTPORT,
  # where chbox-relay connects to the host's 127.0.0.1:HOSTPORT.
  systemd.services.chbox-forward-to-host = {
    wantedBy = [ "multi-user.target" ];
    requires = [ "run-chbox.mount" ];
    after = [ "run-chbox.mount" ];
    path = [ pkgs.socat ];
    serviceConfig = {
      User = "dev";
      # VM ports below 1024 too.
      AmbientCapabilities = [ "CAP_NET_BIND_SERVICE" ];
    };
    script = ''
      while read -r vm_port host_port; do
        socat TCP-LISTEN:"$vm_port",bind=127.0.0.1,fork,reuseaddr \
          VSOCK-CONNECT:2:$((65536 + host_port)) &
      done < /run/chbox/forward-to-host
      wait
    '';
  };

  users.mutableUsers = false;
  users.allowNoPasswordLogin = true; # autologin only
  users.users.dev = {
    isNormalUser = true;
    uid = 1000; # mapped to the host user by virtiofsd, see run.sh
    extraGroups = [ "wheel" ];
  };
  security.sudo.wheelNeedsPassword = false;

  # serial-getty@hvc0 is started by systemd's getty generator from console=hvc0.
  services.getty.autologinUser = "dev";

  # The host passes its $TERM through, so ship terminfo for common terminals.
  environment.enableAllTerminfo = true;

  nixpkgs.config.allowUnfreePredicate = pkg: lib.getName pkg == "claude-code";
  environment.systemPackages = [
    pkgs.git
    pkgs.claude-code
    pkgs.codex
    pkgs.opencode
    # Only exists in the VM: typed into the wrong terminal, it powers off nothing.
    (pkgs.writeShellScriptBin "vm-poweroff" "exec sudo poweroff")
  ];
  # The store is read-only: updating in place can't work.
  environment.variables.DISABLE_AUTOUPDATER = "1";
  environment.variables.OPENCODE_DISABLE_AUTOUPDATE = "1";

  programs.tmux = {
    enable = true;
    terminal = "tmux-256color";
    extraConfig = "set -g focus-events on"; # Claude Code asks for it
  };
  # On the console login: pick up the per-launch data, skip the agents'
  # first-run prompts, and start tmux with the chosen agent in the first pane
  # (a shell once it exits, or right away with none). It runs without
  # permission prompts: the VM is the sandbox. Leaving tmux ends the login;
  # getty logs in again. `vm-poweroff` exits the VM.
  programs.bash.loginShellInit = ''
    if [ -z "''${TMUX-}" ] && [ "$(tty)" = /dev/hvc0 ]; then
      if [ -s /run/chbox/claude-token ]; then
        export CLAUDE_CODE_OAUTH_TOKEN=$(< /run/chbox/claude-token)
      fi
      if [ -s /run/chbox/git-name ]; then
        export GIT_AUTHOR_NAME=$(< /run/chbox/git-name) GIT_COMMITTER_NAME=$(< /run/chbox/git-name)
      fi
      if [ -s /run/chbox/git-email ]; then
        export GIT_AUTHOR_EMAIL=$(< /run/chbox/git-email) GIT_COMMITTER_EMAIL=$(< /run/chbox/git-email)
      fi
      repo=$(< /run/chbox/repo-path)
      # chbox's keys win over what's there; CLAUDE.md is chbox's alone.
      merge() { # FILE BASE FILTER [JQ OPTIONS]: FILE becomes FILE * BASE | FILTER
        local file=$1 base=$2 filter=$3
        shift 3
        [ -s "$file" ] || echo '{}' > "$file"
        (umask 077; ${lib.getExe pkgs.jq} -s "$@" ".[0] * .[1] | $filter" "$file" "$base" > "$file.chbox")
        mv "$file.chbox" "$file"
      }
      merge "$CLAUDE_CONFIG_DIR/.claude.json" ${claudeJson} \
        '.projects[$repo].hasTrustDialogAccepted = true' --arg repo "$repo"
      merge "$CLAUDE_CONFIG_DIR/settings.json" ${claudeSettings} .
      install -m 600 ${sandboxNote} "$CLAUDE_CONFIG_DIR/CLAUDE.md"
      install -m 600 ${sandboxNote} "$CODEX_HOME/AGENTS.md"
      mkdir -p ~/.config ~/.local/share ~/.local/state
      ln -sfn /var/lib/chbox/opencode/config ~/.config/opencode
      ln -sfn /var/lib/chbox/opencode/share ~/.local/share/opencode
      ln -sfn /var/lib/chbox/opencode/state ~/.local/state/opencode
      install -m 600 ${sandboxNote} ~/.config/opencode/AGENTS.md
      case $(< /run/chbox/agent) in
        codex) agent="codex --dangerously-bypass-approvals-and-sandbox" ;;
        opencode) agent="opencode --auto" ;;
        none) exec tmux new-session -A -s main -c "$repo" ;;
        *) agent="claude --dangerously-skip-permissions" ;;
      esac
      exec tmux new-session -A -s main -c "$repo" "$agent; exec bash"
    fi
  '';

  nix.settings = {
    experimental-features = [
      "nix-command"
      "flakes"
    ];
    # nixosSystem pins nixpkgs in /etc/nix/registry.json; skip the global download.
    flake-registry = "";
  };
  nix.channel.enable = false;

  # Every Nix command in the VM, whoever runs it, uses the daemon socket at its
  # standard place. It leads over vsock to chbox-relay on the host, which
  # starts an untrusted client of the host's daemon for each connection. The
  # VM's own daemon has nothing to do: the store is read-only here.
  systemd.services.nix-daemon.enable = false;
  systemd.sockets.nix-daemon.enable = false;
  systemd.services.chbox-nix-daemon = {
    wantedBy = [ "multi-user.target" ];
    wants = [ "getty-pre.target" ];
    before = [ "getty-pre.target" ];
    path = [ pkgs.socat ];
    script = ''
      mkdir -p /nix/var/nix/daemon-socket
      exec socat UNIX-LISTEN:/nix/var/nix/daemon-socket/socket,fork,mode=666,unlink-early \
        VSOCK-CONNECT:2:50000 # chbox-relay's NIX_DAEMON_PORT
    '';
  };

  # virtiofsd holds a host fd per inode the guest caches; make the guest
  # let go of them regularly so the count doesn't creep up to the limit.
  boot.kernel.sysctl."vm.vfs_cache_pressure" = 200;
  systemd.services.chbox-drop-inodes = {
    serviceConfig.Type = "oneshot";
    script = "echo 2 > /proc/sys/vm/drop_caches";
  };
  systemd.timers.chbox-drop-inodes = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnBootSec = "5min";
      OnUnitActiveSec = "5min";
    };
  };
}
