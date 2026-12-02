//! The host's PCI devices, read from sysfs, for passthrough with vfio-pci.
//!
//! The IOMMU puts devices into groups that only go to a VM as a whole: every
//! device of a group, except bridges, which stay with the host.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// A PCI address with its domain, lowercase, like sysfs: 0000:01:00.0.
pub fn parse_addr(s: &str) -> Result<String, String> {
    let s = s.trim().to_ascii_lowercase();
    let full = if s.matches(':').count() == 1 {
        format!("0000:{s}")
    } else {
        s.clone()
    };
    let hex = |p: &str, len| p.len() == len && p.bytes().all(|b| b.is_ascii_hexdigit());
    let ok = match full.split(':').collect::<Vec<_>>().as_slice() {
        [domain, bus, devfn] => match devfn.split_once('.') {
            Some((dev, func)) => {
                hex(domain, 4)
                    && hex(bus, 2)
                    && hex(dev, 2)
                    && u8::from_str_radix(dev, 16).is_ok_and(|d| d < 32)
                    && matches!(func.as_bytes(), [b'0'..=b'7'])
            }
            None => false,
        },
        _ => false,
    };
    if ok {
        Ok(full)
    } else {
        Err(format!("\"{s}\" is not a PCI address like 0000:01:00.0"))
    }
}

/// The address without the usual 0000 domain.
pub fn short_addr(addr: &str) -> &str {
    addr.strip_prefix("0000:").unwrap_or(addr)
}

/// A comma-separated list of PCI addresses.
pub fn parse_addrs(v: &str) -> Result<Vec<String>, String> {
    let mut list: Vec<String> = Vec::new();
    for s in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let addr = parse_addr(s)?;
        if list.contains(&addr) {
            return Err(format!("{} is listed twice", short_addr(&addr)));
        }
        list.push(addr);
    }
    Ok(list)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub addr: String,
    /// Base class, subclass, programming interface: 0x030000 is VGA.
    pub class: u32,
    pub vendor: u16,
    pub device: u16,
    /// The host driver it's bound to now, if any.
    pub driver: Option<String>,
    pub group: Option<u32>,
    /// The display the host booted with.
    pub boot_vga: bool,
}

impl Device {
    /// Bridges stay with the host, even when their group goes to the VM.
    pub fn is_bridge(&self) -> bool {
        self.class >> 16 == 0x06
    }
}

/// Whether the host has an IOMMU enabled: without one, there are no groups.
pub fn iommu_available(sys: &Path) -> bool {
    fs::read_dir(sys.join("kernel/iommu_groups")).is_ok_and(|mut d| d.next().is_some())
}

fn read_hex(path: &Path) -> Option<u32> {
    let s = fs::read_to_string(path).ok()?;
    u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

fn link_name(path: &Path) -> Option<String> {
    let target = fs::read_link(path).ok()?;
    Some(target.file_name()?.to_string_lossy().into_owned())
}

/// The host's PCI devices (`sys` is normally /sys), sorted by address.
pub fn devices(sys: &Path) -> Vec<Device> {
    let Ok(entries) = fs::read_dir(sys.join("bus/pci/devices")) else {
        return Vec::new();
    };
    let mut list: Vec<Device> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            Some(Device {
                addr: e.file_name().to_str()?.to_string(),
                class: read_hex(&p.join("class"))?,
                vendor: read_hex(&p.join("vendor"))? as u16,
                device: read_hex(&p.join("device"))? as u16,
                driver: link_name(&p.join("driver")),
                group: link_name(&p.join("iommu_group")).and_then(|g| g.parse().ok()),
                boot_vga: read_hex(&p.join("boot_vga")) == Some(1),
            })
        })
        .collect();
    list.sort_by(|a, b| a.addr.cmp(&b.addr));
    list
}

/// The devices that go to the VM along with `dev`: its group, without bridges.
pub fn group_of<'a>(dev: &Device, all: &'a [Device]) -> Vec<&'a Device> {
    all.iter()
        .filter(|d| !d.is_bridge())
        .filter(|d| d.addr == dev.addr || (dev.group.is_some() && d.group == dev.group))
        .collect()
}

/// Whether the devices (full addresses) can go to the VM: they exist, aren't
/// bridges, and include their whole IOMMU groups.
pub fn check_passthrough(addrs: &[String], all: &[Device]) -> Result<(), String> {
    for addr in addrs {
        let short = short_addr(addr);
        let dev = all
            .iter()
            .find(|d| &d.addr == addr)
            .ok_or_else(|| format!("PCI device {short} is not on this host"))?;
        if dev.is_bridge() {
            return Err(format!(
                "PCI device {short} is a bridge, it stays with the host"
            ));
        }
        if dev.group.is_none() {
            return Err(format!("PCI device {short} is in no IOMMU group"));
        }
        if let Some(other) = group_of(dev, all).iter().find(|d| !addrs.contains(&d.addr)) {
            return Err(format!(
                "PCI device {short} shares its IOMMU group with {}, which must go to \
                 the VM too ('chbox -m' selects whole groups)",
                short_addr(&other.addr)
            ));
        }
    }
    Ok(())
}

/// Names from the pci.ids database, as lspci shows them.
#[derive(Default)]
pub struct Names {
    vendors: HashMap<u16, String>,
    devices: HashMap<(u16, u16), String>,
    classes: HashMap<u8, String>,
    subclasses: HashMap<(u8, u8), String>,
}

/// Where the build put pci.ids (see flake.nix), and where distributions do.
const PCI_IDS: &[&str] = &[
    match option_env!("CHBOX_PCI_IDS") {
        Some(p) => p,
        None => "/usr/share/hwdata/pci.ids",
    },
    "/usr/share/misc/pci.ids",
];

impl Names {
    pub fn load() -> Self {
        PCI_IDS
            .iter()
            .find_map(|p| fs::read_to_string(p).ok())
            .map_or_else(Names::default, |text| Names::parse(&text))
    }

    /// Vendors and their devices come first, each `XXXX  name`, devices
    /// indented by a tab (and subsystems by two, skipped). Then classes:
    /// `C XX  name`, subclasses indented.
    pub fn parse(text: &str) -> Self {
        let mut n = Names::default();
        let (mut vendor, mut class) = (None, None);
        let split = |s: &str, len| {
            let (id, name) = s.split_at_checked(len)?;
            Some((id.to_string(), name.strip_prefix("  ")?.to_string()))
        };
        for line in text.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("C ") {
                vendor = None;
                class = split(rest, 2).and_then(|(id, name)| {
                    let id = u8::from_str_radix(&id, 16).ok()?;
                    n.classes.insert(id, name);
                    Some(id)
                });
            } else if let Some(rest) = line.strip_prefix('\t') {
                if rest.starts_with('\t') {
                    continue;
                }
                if let Some(v) = vendor
                    && let Some((id, name)) = split(rest, 4)
                    && let Ok(id) = u16::from_str_radix(&id, 16)
                {
                    n.devices.insert((v, id), name);
                } else if let Some(c) = class
                    && let Some((id, name)) = split(rest, 2)
                    && let Ok(id) = u8::from_str_radix(&id, 16)
                {
                    n.subclasses.insert((c, id), name);
                }
            } else {
                class = None;
                vendor = split(line, 4).and_then(|(id, name)| {
                    let id = u16::from_str_radix(&id, 16).ok()?;
                    n.vendors.insert(id, name);
                    Some(id)
                });
            }
        }
        n
    }

    /// Like "Ethernet controller", or the class number if unknown.
    pub fn class(&self, dev: &Device) -> String {
        let (base, sub) = ((dev.class >> 16) as u8, (dev.class >> 8) as u8);
        self.subclasses
            .get(&(base, sub))
            .or_else(|| self.classes.get(&base))
            .cloned()
            .unwrap_or_else(|| format!("class {:04x}", dev.class >> 8))
    }

    /// Like "Intel Corporation I211 Gigabit Network Connection", or the IDs.
    pub fn name(&self, dev: &Device) -> String {
        let ids = format!("{:04x}:{:04x}", dev.vendor, dev.device);
        match (
            self.vendors.get(&dev.vendor),
            self.devices.get(&(dev.vendor, dev.device)),
        ) {
            (Some(v), Some(d)) => format!("{v} {d}"),
            (Some(v), None) => format!("{v} device {ids}"),
            _ => format!("device {ids}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    #[test]
    fn addresses() {
        assert_eq!(parse_addr("01:00.0").unwrap(), "0000:01:00.0");
        assert_eq!(parse_addr(" 0000:0A:1f.7 ").unwrap(), "0000:0a:1f.7");
        assert_eq!(short_addr("0000:01:00.0"), "01:00.0");
        assert_eq!(short_addr("0001:01:00.0"), "0001:01:00.0");
        for bad in [
            "",
            "1:00.0",
            "01:00",
            "01:20.0",
            "01:00.8",
            "0:01:00.0",
            "x1:00.0",
        ] {
            assert!(parse_addr(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            parse_addrs("01:00.0, 0000:01:00.1,").unwrap(),
            ["0000:01:00.0", "0000:01:00.1"]
        );
        assert_eq!(
            parse_addrs("01:00.0,0000:01:00.0").unwrap_err(),
            "01:00.0 is listed twice"
        );
    }

    #[test]
    fn names() {
        let ids = "# comment\n\
                   10de  NVIDIA Corporation\n\
                   \t2204  GA102 [GeForce RTX 3090]\n\
                   \t\t1043 87b3  ROG\n\
                   8086  Intel Corporation\n\
                   C 02  Network controller\n\
                   \t00  Ethernet controller\n\
                   C 03  Display controller\n";
        let n = Names::parse(ids);
        let dev = |class, vendor, device| Device {
            addr: String::new(),
            class,
            vendor,
            device,
            driver: None,
            group: None,
            boot_vga: false,
        };
        let gpu = dev(0x030000, 0x10de, 0x2204);
        assert_eq!(n.name(&gpu), "NVIDIA Corporation GA102 [GeForce RTX 3090]");
        assert_eq!(n.class(&gpu), "Display controller");
        let nic = dev(0x020000, 0x8086, 0x1539);
        assert_eq!(n.name(&nic), "Intel Corporation device 8086:1539");
        assert_eq!(n.class(&nic), "Ethernet controller");
        assert_eq!(n.name(&dev(0x0c0330, 1, 2)), "device 0001:0002");
        assert_eq!(n.class(&dev(0x0c0330, 1, 2)), "class 0c03");
    }

    fn fake_device(sys: &Path, addr: &str, class: &str, group: u32, driver: Option<&str>) {
        let dev = sys.join("devices/pci0000:00").join(addr);
        fs::create_dir_all(&dev).unwrap();
        for (file, value) in [("class", class), ("vendor", "0x10de"), ("device", "0x2204")] {
            fs::write(dev.join(file), format!("{value}\n")).unwrap();
        }
        let groups = sys.join("kernel/iommu_groups");
        fs::create_dir_all(groups.join(group.to_string())).unwrap();
        symlink(groups.join(group.to_string()), dev.join("iommu_group")).unwrap();
        if let Some(driver) = driver {
            let d = sys.join("bus/pci/drivers").join(driver);
            fs::create_dir_all(&d).unwrap();
            symlink(d, dev.join("driver")).unwrap();
        }
        fs::create_dir_all(sys.join("bus/pci/devices")).unwrap();
        symlink(&dev, sys.join("bus/pci/devices").join(addr)).unwrap();
    }

    #[test]
    fn sysfs() {
        let sys = std::env::temp_dir().join(format!("chbox-test-{}-sysfs", std::process::id()));
        let _ = fs::remove_dir_all(&sys);
        assert!(!iommu_available(&sys));
        assert!(devices(&sys).is_empty());
        fake_device(&sys, "0000:01:00.1", "0x040300", 14, Some("snd_hda_intel"));
        fake_device(&sys, "0000:01:00.0", "0x030000", 14, Some("nvidia"));
        fake_device(&sys, "0000:00:01.0", "0x060400", 14, Some("pcieport"));
        fake_device(&sys, "0000:02:00.0", "0x020000", 15, None);
        fs::write(sys.join("devices/pci0000:00/0000:01:00.0/boot_vga"), "1\n").unwrap();
        assert!(iommu_available(&sys));

        let all = devices(&sys);
        let addrs: Vec<&str> = all.iter().map(|d| d.addr.as_str()).collect();
        assert_eq!(
            addrs,
            [
                "0000:00:01.0",
                "0000:01:00.0",
                "0000:01:00.1",
                "0000:02:00.0"
            ]
        );
        let gpu = &all[1];
        assert_eq!(
            (gpu.class, gpu.group, gpu.boot_vga),
            (0x030000, Some(14), true)
        );
        assert_eq!(gpu.driver.as_deref(), Some("nvidia"));
        assert_eq!((all[3].driver.as_ref(), all[3].boot_vga), (None, false));
        assert!(all[0].is_bridge());
        let group: Vec<&str> = group_of(gpu, &all)
            .iter()
            .map(|d| d.addr.as_str())
            .collect();
        assert_eq!(group, ["0000:01:00.0", "0000:01:00.1"]);
        assert_eq!(group_of(&all[3], &all).len(), 1);

        let check = |addrs: &[&str]| {
            let addrs: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
            check_passthrough(&addrs, &all)
        };
        assert!(check(&["0000:01:00.0", "0000:01:00.1", "0000:02:00.0"]).is_ok());
        assert!(
            check(&["0000:01:00.0"])
                .unwrap_err()
                .starts_with("PCI device 01:00.0 shares its IOMMU group with 01:00.1,")
        );
        assert_eq!(
            check(&["0000:00:01.0"]).unwrap_err(),
            "PCI device 00:01.0 is a bridge, it stays with the host"
        );
        assert_eq!(
            check(&["0000:09:00.0"]).unwrap_err(),
            "PCI device 09:00.0 is not on this host"
        );
        fs::remove_dir_all(PathBuf::from(&sys)).unwrap();
    }
}
