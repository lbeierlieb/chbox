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
  # Written at login: the port forwards and PCI devices are per launch.
  sandboxNote = pkgs.writeShellScript "chbox-note" ''
    setting() { sed -n "s/^$1=//p" /run/chbox/settings; }
    cat <<'EOF'
    # Running in chbox

    You run in a chbox VM, sandboxed from the host. The user works on the host.

    ## The project directory
    - It's shared from the host at the same path; your files there are the user's
      on the host.
    - `.git/hooks`, `.git/config` (and what it includes, `core.hooksPath`,
      submodules' hooks and config) are read-only, even for root: the host's git
      would run code from them. `git config` writes and installing hooks fail;
      ask the user to do them on the host. Commits, branches etc. work.

    ## What persists
    Only the project directory and the agents' state (/var/lib/chbox: logins,
    sessions, settings, memory) survive `vm-poweroff`. The rest of the VM, your
    home directory and /tmp included, is in RAM and gone after it: put what
    should last in the project directory, and get tools with `nix shell` or
    `nix run` instead of installing them.

    ## The host and the network
    - You have none of the user's credentials: no SSH keys, no GitHub (`gh`)
      login, no cloud logins. Git over SSH fails ("Host key verification
      failed"); public HTTPS fetches work. Leave pushing, PRs and anything that
      needs the user's accounts to the user, or ask them to run it.
    - The internet is reachable; the host, its LAN and other private addresses
      are not, except through the port forwards below.
    EOF
    to_vm=$(setting FORWARD_TO_VM) to_host=$(setting FORWARD_TO_HOST)
    if [ -z "$to_vm$to_host" ]; then
      echo "- No port forwards are set. The user can add them in chbox's settings"
      echo "  (FORWARD_TO_VM, FORWARD_TO_HOST), for the next boot."
    else
      echo "- Port forwards (changes take effect on the next boot):"
      for f in $to_vm; do
        addr=''${f%%/*} ports=''${f#*/}
        echo "  - port ''${ports%%:*} on the host ($addr) goes to localhost:''${ports##*:} here:"
        echo "    listen on 127.0.0.1:''${ports##*:} (or 0.0.0.0)"
      done
      for f in $to_host; do
        ports=''${f#*/}
        echo "  - localhost:''${ports##*:} here goes to the host's localhost:''${ports%%:*}"
      done
    fi
    if [ -s /run/chbox/pci-devices ]; then
      echo
      echo "## PCI devices from the host"
      echo "Passed through with vfio-pci (the host can't use them while the VM runs):"
      while IFS=$'\t' read -r host_addr ids class name; do
        here=
        for dev in /sys/bus/pci/devices/*; do
          [ "$(< "$dev/vendor"):$(< "$dev/device")" = "0x''${ids%:*}:0x''${ids#*:}" ] \
            && here+=" ''${dev##*/}"
        done
        echo "- $name ($class, $ids), host address $host_addr, here at''${here:- an unknown address}"
      done < /run/chbox/pci-devices
    fi
    cat <<'EOF'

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
    - Never search the whole filesystem (`find /` and the like): /nix/store is
      shared from the host over virtiofs, and walking it exhausts the host's file
      descriptors. Every program then fails with "cannot open shared object file:
      Error 23". To recover, push the inode cache out with memory pressure from
      bash alone (`s=x; for ((i=0;i<30;i++)); do s=$s$s; done; unset s`, about
      1 GB), then `sudo sh -c 'echo 2 > /proc/sys/vm/drop_caches'`.
    EOF
  '';

  # The agents, with the keys from the menu (in /run/chbox) in their own
  # environment only. Claude prefers the subscription token to an API key.
  claude = pkgs.writeShellScriptBin "claude" ''
    if [ -s /run/chbox/claude-token ]; then
      export CLAUDE_CODE_OAUTH_TOKEN=$(< /run/chbox/claude-token)
    elif [ -s /run/chbox/anthropic-api-key ]; then
      export ANTHROPIC_API_KEY=$(< /run/chbox/anthropic-api-key)
    fi
    exec ${lib.getExe pkgs.claude-code} "$@"
  '';
  opencode = pkgs.writeShellScriptBin "opencode" ''
    if [ -s /run/chbox/anthropic-api-key ]; then
      export ANTHROPIC_API_KEY=$(< /run/chbox/anthropic-api-key)
    fi
    if [ -s /run/chbox/openai-api-key ]; then
      export OPENAI_API_KEY=$(< /run/chbox/openai-api-key)
    fi
    exec ${lib.getExe pkgs.opencode} "$@"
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

  # Per-launch data from run.sh: settings (with the git identity), the keys,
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
    claude
    pkgs.codex
    opencode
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
  # (a shell once it exits, or right away with none). By default it runs
  # without permission prompts: the VM is the sandbox. Leaving tmux ends the
  # login; getty logs in again. `vm-poweroff` exits the VM.
  programs.bash.loginShellInit = ''
    if [ -z "''${TMUX-}" ] && [ "$(tty)" = /dev/hvc0 ]; then
      # The settings, as resolved on the host.
      setting() { sed -n "s/^$1=//p" /run/chbox/settings; }
      git_name=$(setting GIT_NAME) git_email=$(setting GIT_EMAIL)
      if [ -n "$git_name" ]; then
        export GIT_AUTHOR_NAME=$git_name GIT_COMMITTER_NAME=$git_name
      fi
      if [ -n "$git_email" ]; then
        export GIT_AUTHOR_EMAIL=$git_email GIT_COMMITTER_EMAIL=$git_email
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
      # An API key (Claude's last 20 characters of it) counts as approved.
      merge "$CLAUDE_CONFIG_DIR/.claude.json" ${claudeJson} \
        '.projects[$repo].hasTrustDialogAccepted = true
         | if $key == "" then . else
             .customApiKeyResponses.approved |= ((. // []) + [$key | .[-20:]] | unique)
           end' \
        --arg repo "$repo" --arg key "$(cat /run/chbox/anthropic-api-key 2>/dev/null)"
      merge "$CLAUDE_CONFIG_DIR/settings.json" ${claudeSettings} .
      mkdir -p ~/.config ~/.local/share ~/.local/state
      ln -sfn /var/lib/chbox/opencode/config ~/.config/opencode
      ln -sfn /var/lib/chbox/opencode/share ~/.local/share/opencode
      ln -sfn /var/lib/chbox/opencode/state ~/.local/state/opencode
      note() { # SETTING FILE
        if [ "$(setting "$1")" = on ]; then
          (umask 077; ${sandboxNote} > "$2")
        else
          rm -f "$2"
        fi
      }
      note CLAUDE_NOTE "$CLAUDE_CONFIG_DIR/CLAUDE.md"
      note CODEX_NOTE "$CODEX_HOME/AGENTS.md"
      note OPENCODE_NOTE ~/.config/opencode/AGENTS.md
      # Codex only takes a key as its login. It replaces another login (e.g.
      # with ChatGPT) in this directory's state.
      if [ -s /run/chbox/openai-api-key ]; then
        codex login --with-api-key < /run/chbox/openai-api-key > /dev/null
      fi
      agent=$(setting AGENT)
      if [ "$agent" = none ]; then
        exec tmux new-session -A -s main -c "$repo"
      fi
      if [ "$(setting "''${agent^^}_PROMPTS")" = skip ]; then
        case $agent in
          claude) agent+=" --dangerously-skip-permissions" ;;
          codex) agent+=" --dangerously-bypass-approvals-and-sandbox" ;;
          opencode) agent+=" --auto" ;;
        esac
      fi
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
