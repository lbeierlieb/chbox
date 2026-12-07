//! Settings for chbox: run.sh calls this from the directory being boxed
//! (canonical path), and reads the values from `resolve`.

mod menu;

use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;

use chbox_config::config::{self, Config, Kind, SETTINGS};
use chbox_config::pci;

/// `menu`: the user chose to quit instead of booting.
const EXIT_QUIT: u8 = 3;

fn usage(home: &std::path::Path) -> String {
    let mut s = format!(
        "usage: chbox [option]
Boots a sandbox VM with the current directory shared into it, at the same path.
The first time in a directory, it opens the settings menu.

  -m, --menu      open the settings menu for this directory before booting
  --show-config   print the settings for this directory and where each comes from
  --config-path   print the path of this directory's config file
  -h, --help      show this help

Settings come from (later wins): built-in defaults,
{0}/defaults.conf, the directory's file under
{0}/dirs/, and CHBOX_<KEY> environment variables.
The agents' logins, sessions and settings persist per directory, under
{0}/state/.
The agents' keys are per account (see ACCOUNT), in {0}/accounts/<name>/.
",
        home.display()
    );
    for st in SETTINGS {
        s += &format!("  {:<10} {} (default {})\n", st.key, st.help, st.default);
    }
    s
}

fn print_warnings(c: &Config) {
    for w in &c.warnings {
        eprintln!("chbox: warning: {w}");
    }
}

fn run() -> Result<ExitCode, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let home = config::config_home()?;
    let dir = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    let load = || {
        let mut c = Config::load(&dir, &home, |k| std::env::var(k).ok())?;
        c.read_git();
        Ok::<_, String>(c)
    };

    match args.as_slice() {
        ["help"] => print!("{}", usage(&home)),
        ["path"] => println!("{}", config::dir_config_path(&home, &dir).display()),
        ["state-path"] => println!("{}", config::dir_state_path(&home, &dir).display()),
        ["show"] => {
            let c = load()?;
            print_warnings(&c);
            print!("{}", c.show());
        }
        // KEY=value lines. Values are validated and normalized: plain words, or
        // for lists, space-separated words.
        ["resolve"] => {
            let c = load()?;
            print_warnings(&c);
            c.check_combination()?;
            c.check_account()?;
            for s in SETTINGS {
                let mut value = s.resolved(&c.effective(s.key).0);
                if s.kind == Kind::Devices && !value.is_empty() {
                    let sys = Path::new("/sys");
                    if pci::iommu_available(sys) {
                        let addrs: Vec<String> = value.split(' ').map(String::from).collect();
                        pci::check_passthrough(&addrs, &pci::devices(sys))?;
                    } else {
                        // Not fatal: the same settings may be used on hosts
                        // without one.
                        eprintln!(
                            "chbox: warning: this host has no IOMMU enabled, \
                             booting without the PCI devices"
                        );
                        value.clear();
                    }
                }
                println!("{}={value}", s.key);
            }
        }
        // For the guest's sandbox note: per device, ADDR, VENDOR:DEVICE, class
        // and name, tab-separated.
        ["pci-info", addrs @ ..] => {
            let all = pci::devices(Path::new("/sys"));
            let names = pci::Names::pci();
            for d in all.iter().filter(|d| addrs.contains(&d.addr.as_str())) {
                println!(
                    "{}\t{:04x}:{:04x}\t{}\t{}",
                    d.addr,
                    d.vendor,
                    d.device,
                    names.class(d),
                    names.name(d)
                );
            }
        }
        // Exits 0 to boot, EXIT_QUIT to quit. With --first-run, only shows
        // the menu if the directory has no config yet and there's a terminal.
        ["menu", rest @ ..] if rest.is_empty() || rest == ["--first-run"] => {
            let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let c = load()?;
            if !rest.is_empty() && (!tty || c.dir_path.exists()) {
                return Ok(ExitCode::SUCCESS);
            }
            if !tty {
                return Err("--menu needs a terminal".into());
            }
            return Ok(match menu::run(c)? {
                menu::Outcome::Boot => ExitCode::SUCCESS,
                menu::Outcome::Quit => ExitCode::from(EXIT_QUIT),
            });
        }
        _ => {
            eprintln!("usage: chbox-config help|path|state-path|show|resolve|pci-info ADDR...|menu [--first-run]");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    run().unwrap_or_else(|e| {
        eprintln!("chbox: error: {e}");
        ExitCode::FAILURE
    })
}
