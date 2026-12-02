{
  description = "cloud-hypervisor sandbox for AI-assisted development";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};

      guest = nixpkgs.lib.nixosSystem {
        inherit system;
        modules = [ ./guest.nix ];
      };
      cfg = guest.config;
      # Store paths the guest registers in its Nix database at boot.
      closure = pkgs.closureInfo { rootPaths = [ cfg.system.build.toplevel ]; };

      # Per-directory settings and the settings menu.
      chbox-config = pkgs.rustPlatform.buildRustPackage {
        pname = "chbox-config";
        version = "0.1.0";
        src = ./chbox-config;
        cargoLock.lockFile = ./chbox-config/Cargo.lock;
      };
    in
    {
      packages.${system} = {
        inherit chbox-config;
        default = pkgs.writeShellApplication {
          name = "chbox";
          runtimeInputs =
            with pkgs;
            [
              cloud-hypervisor
              virtiofsd
              bubblewrap
              coreutils
              util-linux
              findutils
              gawk
              git
              e2fsprogs
              passt
              iproute2
              nftables
            ]
            ++ [
              chbox-config
              # For `claude setup-token` on first run. The guest's pkgs allows this
              # unfree package, and it is the same store path as in the VM.
              guest.pkgs.claude-code
            ];
          text = ''
            KERNEL=${cfg.boot.kernelPackages.kernel.dev}/vmlinux
            INITRD=${cfg.system.build.initialRamdisk}/${cfg.system.boot.loader.initrdFile}
            TOPLEVEL=${cfg.system.build.toplevel}
            REGISTRATION=${closure}/registration
          ''
          + builtins.readFile ./run.sh;
        };
      };
    };
}
