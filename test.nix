# The integration test: chbox-test (see chbox-test.nix) in a NixOS test VM,
# with everything it can test: chbox boots its VM with cloud-hypervisor on
# nested KVM, and passes through a NIC QEMU emulates, behind an IOMMU.
{
  pkgs,
  chbox-test,
}:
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
    environment.systemPackages = [ chbox-test ];
  };

  testScript = ''
    from datetime import timedelta

    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -c /dev/kvm")
    # The device for PCI passthrough.
    nic = machine.succeed("grep -l 0x10d3 /sys/bus/pci/devices/*/device").split("/")[-2]
    machine.succeed(
        f"su - alice -c 'chbox-test --pci {nic}' >&2",
        timeout=timedelta(minutes=30),
    )
  '';
}
