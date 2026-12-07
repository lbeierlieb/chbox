# chbox

A sandbox VM for AI coding agents. Run `chbox` in a project directory and it
boots a small NixOS VM with [cloud-hypervisor](https://www.cloudhypervisor.org/),
with that directory shared into it at the same path, and starts Claude Code,
Codex or opencode inside. The agent can run anything without asking: the VM is
the sandbox, not the agent's permission prompts.

![chbox: the settings menu, booting the VM, and Claude Code inside it](docs/demo.gif)

```
cd ~/git/my-project
nix run github:lbeierlieb/chbox
```

## What the agent gets, and what it doesn't

The VM sees:

- **The project directory**, read-write, at its host path. Files it creates
  belong to you on the host. `.git/hooks`, `.git/config` and the files git
  would run code from are read-only, even for root in the VM, so the agent
  can't plant something that runs on the host the next time you use git.
- **The host's Nix store**, read-only, and the host's Nix daemon as an
  untrusted client: `nix build` in the VM builds on the host, and the results
  appear right away. The VM has no store of its own.
- **The internet**, but not your network: private and local addresses (LAN,
  localhost, the host's own addresses) are blocked, except for the ports you
  forward.
- **Its keys and logins**: API keys from the account you choose, and the
  agents' logins, sessions and settings, kept per directory across boots.

It doesn't see your home directory, your SSH keys, your other projects or
their agent state.

## Requirements

- Linux on x86_64, with KVM (`/dev/kvm` writable by you)
- Nix with a daemon (a multi-user install), recent enough for
  `nix daemon --process-ops`
- Unprivileged user namespaces (for bubblewrap and pasta). On Ubuntu 24.04:
  `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`
- For PCI passthrough only: an IOMMU, and sudo

## Usage

```
chbox             boot the VM for this directory (the first time, the settings menu opens)
chbox --menu      change the settings first
chbox --show-config
chbox --help
```

In the VM you're in tmux, with the agent in the first window. `vm-poweroff`
shuts the VM down and returns to your shell. One VM per directory: a second
`chbox` in the same directory refuses to start.

## Settings

Set per directory in the menu, or in `~/.config/chbox/defaults.conf` for all
directories, or for one run as `CHBOX_<KEY>=...` in the environment.
`chbox --help` lists them all; the main ones:

| Setting | Default | |
|---|---|---|
| `CPUS`, `MEMORY` | `4`, `8G` | the VM's size |
| `AGENT` | `claude` | `claude`, `codex`, `opencode`, or `none` for a shell |
| `ACCOUNT` | `default` | whose keys the agents get, or `none` to log in in the VM |
| `FORWARD_TO_VM` | | host ports forwarded into the VM, e.g. `8080:3000` |
| `FORWARD_TO_HOST` | | host localhost ports the VM may reach, e.g. `5432` |
| `NESTED` | `on` | KVM inside the VM, e.g. for NixOS tests' `driverInteractive` |
| `PCI_DEVICES` | | host PCI devices passed through with vfio-pci |
| `CLAUDE_PROMPTS` etc. | `skip` | whether the agent asks before running commands |
| `CLAUDE_NOTE` etc. | `on` | whether the agent is told about the VM and its Nix setup |

### Accounts

Keys live in `~/.config/chbox/accounts/<name>/` (`claude-token`,
`anthropic-api-key`, `openai-api-key`, mode 600), set from the menu. Use
several accounts to keep, say, work and private keys apart; each directory
picks one. Without keys, log in inside the VM: the login is kept for that
directory.

## Development

```
nix flake check -L          # unit tests, clippy, and the integration test
nix run .#chbox-test        # the integration test, directly on this host
```

The integration test (`chbox-test`) boots chbox twice in a fresh directory and
checks it from inside and outside. `nix flake check` runs it in a NixOS VM with
nested KVM and an emulated NIC for PCI passthrough; that needs KVM nested two
levels deep. Directly on a host, add `--pci ADDR` to test passthrough with a
device of yours, or `--no-nested` if the host has no nested KVM.

Every other day, CI updates `flake.lock` and `Cargo.lock`, runs the unit tests
and `chbox-test` on a GitHub runner (no passthrough there), and pushes the
update to `main` if they pass, or to `update-locks-failed` if not.
