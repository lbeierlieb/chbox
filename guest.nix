{
  config,
  lib,
  pkgs,
  modulesPath,
  ...
}:
let
  # Home is a tmpfs, so these are copied fresh on every boot. The login adds
  # the boxed directory, whose path is only known then, as a trusted project.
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
    "virtio_blk"
    "ext4"
    "overlay"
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
  # /nix/store = host store (read-only, virtiofs) + throwaway disk (writes).
  fileSystems."/nix/.ro-store" = {
    device = "nixstore";
    fsType = "virtiofs";
    options = [ "ro" ];
    neededForBoot = true;
  };
  fileSystems."/nix/.rw-store" = {
    device = "/dev/disk/by-label/chbox-store";
    fsType = "ext4";
    neededForBoot = true;
  };
  fileSystems."/nix/store" = {
    overlay = {
      lowerdir = [ "/nix/.ro-store" ];
      upperdir = "/nix/.rw-store/store";
      workdir = "/nix/.rw-store/work";
    };
    neededForBoot = true;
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
  # Per-launch data from run.sh: claude-token, git-name, git-email,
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
  ];
  # The store is read-only and the VM throwaway: updating in place can't work.
  environment.variables.DISABLE_AUTOUPDATER = "1";

  programs.tmux = {
    enable = true;
    terminal = "tmux-256color";
    extraConfig = "set -g focus-events on"; # Claude Code asks for it
  };
  # On the console login: pick up the per-launch data, skip Claude's first-run
  # prompts, and start tmux with Claude in the first pane (a shell once Claude
  # exits). Leaving tmux ends the login; getty logs in again. `sudo poweroff`
  # exits the VM.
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
      if [ ! -e ~/.claude.json ]; then
        (umask 077; ${lib.getExe pkgs.jq} --arg repo "$repo" \
          '.projects[$repo].hasTrustDialogAccepted = true' ${claudeJson} > ~/.claude.json)
      fi
      mkdir -p ~/.claude
      [ -e ~/.claude/settings.json ] || install -m 600 ${claudeSettings} ~/.claude/settings.json
      exec tmux new-session -A -s main -c "$repo" \
        "claude --dangerously-skip-permissions; exec bash"
    fi
  '';

  nix.settings = {
    experimental-features = [
      "nix-command"
      "flakes"
    ];
    trusted-users = [ "dev" ];
    # nixosSystem pins nixpkgs in /etc/nix/registry.json; skip the global download.
    flake-registry = "";
  };
  nix.channel.enable = false;

  # The Nix database starts empty each boot: register the guest's own closure
  # (passed by the runner as chbox.registration=...) before nix-daemon starts.
  systemd.services.chbox-register-store = {
    # Same ordering as nixpkgs' register-nix-paths (qemu-vm.nix): early in
    # boot, before anything (including nix-daemon) can use the store.
    unitConfig.DefaultDependencies = false;
    wantedBy = [ "sysinit.target" ];
    before = [
      "sysinit.target"
      "shutdown.target"
      "nix-daemon.socket"
      "nix-daemon.service"
    ];
    after = [ "local-fs.target" ];
    conflicts = [ "shutdown.target" ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
    };
    script = ''
      if [[ "$(< /proc/cmdline)" =~ chbox.registration=([^ ]*) ]]; then
        ${config.nix.package}/bin/nix-store --load-db < "''${BASH_REMATCH[1]}"
      fi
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
