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

      # Per-directory settings and the settings menu.
      chbox-config = pkgs.rustPlatform.buildRustPackage {
        pname = "chbox-config";
        version = "0.1.0";
        src = ./chbox-config;
        cargoLock.lockFile = ./chbox-config/Cargo.lock;
        # Device names for the PCI passthrough menu, and for the USB devices
        # on USB controllers.
        env.CHBOX_PCI_IDS = "${pkgs.hwdata}/share/hwdata/pci.ids";
        env.CHBOX_USB_IDS = "${pkgs.hwdata}/share/hwdata/usb.ids";
      };

      # The root helper for PCI passthrough, run with sudo.
      chbox-vfio = pkgs.writeShellApplication {
        name = "chbox-vfio";
        runtimeInputs = with pkgs; [
          coreutils
          util-linux
        ];
        text = builtins.readFile ./vfio.sh;
      };
    in
    {
      # `nix flake check -L`, e.g. after updating flake.lock or Cargo.lock.
      checks.${system} = {
        # The unit tests (the build runs them), and clippy without warnings.
        chbox-config = chbox-config.overrideAttrs (old: {
          nativeCheckInputs = (old.nativeCheckInputs or [ ]) ++ [ pkgs.clippy ];
          postCheck = "cargo clippy --offline --all-targets -- -D warnings";
        });
        # chbox-test in a VM, with nested KVM and PCI passthrough: needs KVM
        # with nested virtualization.
        integration = import ./test.nix {
          inherit pkgs;
          inherit (self.packages.${system}) chbox-test;
        };
      };

      packages.${system} = {
        inherit chbox-config chbox-vfio;
        # Tests chbox on this host: `nix run .#chbox-test -- --help`.
        chbox-test = import ./chbox-test.nix {
          inherit pkgs;
          chbox = self.packages.${system}.default;
          guestPkgs = guest.pkgs;
        };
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
              passt
              iproute2
              nftables
            ]
            ++ [ chbox-config ];
          text = ''
            KERNEL=${cfg.boot.kernelPackages.kernel.dev}/vmlinux
            INITRD=${cfg.system.build.initialRamdisk}/${cfg.system.boot.loader.initrdFile}
            TOPLEVEL=${cfg.system.build.toplevel}
            VFIO_HELPER=${chbox-vfio}/bin/chbox-vfio
          ''
          + builtins.readFile ./run.sh;
        };
      };
    };
}
