# recqemu

Start a virtual machine from Rust and work in it like a person would: read its serial console, log in, run commands, press keys and take screenshots.

LevitateOS uses it to boot and install its operating systems in virtual machines. Each machine is a temporary libvirt domain in your own user session (`qemu:///session`), so no root is needed, and you can watch it in Cockpit (Virtual Machines, user session) or with `virsh -c qemu:///session list`. libvirt runs QEMU as your user. The machine is gone when your program drops it, unless you choose to keep it running.

recqemu is a library; there is no command-line program. To run commands in a guest over SSH, see [recshuttle](https://github.com/LevitateOS/recshuttle).

## Usage

```rust
use recqemu::libvirt::{DiskCache, Domain, DomainSpec, SerialTarget, UefiVars};
use recqemu::serial::Console;

let spec = DomainSpec {
    name: "levitate-live-boot".into(),
    title: "Scenario VM levitate-live-boot".into(),
    memory_mib: DomainSpec::DEFAULT_MEMORY_MIB,
    vcpus: DomainSpec::DEFAULT_VCPUS,
    uefi_code: recqemu::find_ovmf()?,
    uefi_vars: UefiVars::Fresh { template: recqemu::find_ovmf_vars()?, path: vars_path },
    disk: Some(disk),                 // virtio, qcow2 or raw (detected)
    extra_disks: vec![],              // more virtio disks (vdb, vdc, ...), never booted
    disk_cache: DiskCache::Default,   // Throwaway: cache='unsafe' for disks thrown away after the run
    boot_iso: Some(iso),              // booted first: a CD and a read-only disk
    extra_cdroms: vec![],             // CDs that are not booted
    ssh_forward: Some(port),          // 127.0.0.1:port -> guest 22 (passt)
    serial: SerialTarget::Socket(socket.clone()),
    serial_log: log,                  // every serial line, appended
    suspend_to_mem: false,            // S3 suspend-to-RAM, with a screen that survives it
};
let domain = Domain::create_paused(&spec)?;   // paused: no output is missed
let mut console = Console::connect(&socket, Duration::from_secs(20))?;
domain.resume()?;
// ... console.wait_for_boot(...), console.login(...), console.exec(...)
// Dropping `domain` destroys it; a guest reboot or power-off ends it too.
// A running domain of the same name is an error, never killed.
```

Each domain has the memory and CPUs its spec gives (KVM when `/dev/kvm` exists, else TCG
with every CPU feature it can emulate), a
q35 machine with UEFI (OVMF), user networking through passt, a VNC display on
127.0.0.1 for Cockpit, a port for the QEMU guest agent, and `on_reboot`/`on_poweroff` set to destroy, so a
guest reboot ends the domain and the caller starts the next boot.
`SerialTarget::Pty` instead gives a pty for `virsh console`
(`cargo xtask run`), and `Domain::keep_running` leaves a domain running after
its handle is dropped.

The VM's keyboard and screen, to act like a person at it (for example, to type
a password at the login screen):

```rust
domain.send_keys(&["KEY_ENTER"])?;              // one chord: the keys held together (virsh send-key --codeset linux)
domain.type_text("scenario-test-only")?;        // one chord per character, US layout, shift where needed
domain.screenshot(Path::new("greeter.png"))?;   // the screen as a PNG (virsh screenshot)
```

### Utilities

```rust
let ovmf = find_ovmf()?;          // the host's OVMF code image
let vars = find_ovmf_vars()?;     // the VARS template paired with it
create_disk(Path::new("disk.qcow2"), "20G")?;   // qemu-img
create_overlay(Path::new("disk.qcow2"), Path::new("run.qcow2"))?;   // writes stay in run.qcow2
```

## OVMF Search Paths

The host's packages only (libvirt's QEMU runs every VM, so its host's
firmware is the one that matches): the Fedora, Debian/Ubuntu, Arch and NixOS
CODE/VARS pairs in `OVMF_FILES` in `src/lib.rs`.

## Serial test protocol

`serial::protocol` and `guest/serial-test.sh` are the two sides of it: the
guest script (installed as a profile.d script by a test medium's test tree;
release media never carry it) turns echo
off on the serial console, empties the prompt and prints `SHELL_READY_MARKER`;
`Console::exec` (the `Guest` interface, which `recshuttle::Remote` also
implements; a command that runs out of time is `Outcome::TimedOut`, and its
late output is drained before the next one) wraps each command in unique
`printf`-printed markers and reads
its exit status, and `Console::login` drives getty and confirms the shell
with a marker probe. The markers work with echo on, so `exec` also drives a
plain shell without the guest script: `Console::wait_shell` waits for an
autologin shell with the same probe. `exec` reads whole lines, however the
output pauses inside one; `recv_line` and the waits for prompts also see a
line that has not ended.

Domains get a 1920x1080 virtio display (`<resolution>`), so a guest that sets no
display mode of its own gives screenshots of that size. With `suspend_to_mem`
the screen is a virtio-gpu-pci of the same size that is not reset across S3.

## Requirements

- libvirt with the QEMU driver: `sudo dnf install libvirt-daemon-kvm libvirt-client`
  (the session daemon starts on demand)
- passt: `sudo dnf install passt`
- OVMF: `sudo dnf install edk2-ovmf`
- qemu-img (for `create_disk` and `create_overlay`)
- Cockpit with `cockpit-machines`, to manage the VMs in a browser (optional)

In the LevitateOS workspace, `cargo xtask doctor` checks all of these but Cockpit.

### An ISO that cannot be opened on Fedora or RHEL

SELinux decides, next to the file permissions, which files a virtual machine may read. When QEMU reports "permission denied" for an ISO that everybody may read, give the file the label for virtual machine images:

```sh
sudo chcon -t virt_content_t -- /absolute/path/to/product.iso
```

This changes only the label, not the file's contents.

## Building

recqemu is built inside the LevitateOS repository, with the crates it shares (Linux x86_64, Rust 1.93 or newer):

```sh
git clone --recurse-submodules https://github.com/LevitateOS/LevitateOS.git
cd LevitateOS
cargo build --release -p recqemu
```

## License

MIT OR Apache-2.0, at your choice: [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).
