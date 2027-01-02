//! Scenario VMs as libvirt domains, so they can be watched and managed in
//! Cockpit (Virtual Machines) or with `virsh`.
//!
//! Each VM is a transient domain on the user's libvirt session
//! (`qemu:///session`, [`URI`]): libvirt
//! runs QEMU as the user. SELinux also requires VM-readable input labels.
//! User-mode networking (passt) forwards the guest's SSH to
//! localhost. A guest reboot or power-off ends the domain, as `-no-reboot`
//! did. The serial port goes to a unix socket the caller connects to (or a
//! pty for `virsh console`), with a transcript in a log file; the screen is
//! a VNC display Cockpit shows.

use anyhow::{bail, Context, Result};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{disk_image_format, GUEST_SSH_PORT, HOSTFWD_ADDRESS};

/// The libvirt connection every scenario VM runs on: the user's session.
pub const URI: &str = "qemu:///session";

/// The libvirt connection scenario VMs use ([`URI`]).
pub fn uri() -> &'static str {
    URI
}

/// Where the guest's serial port goes.
#[derive(Clone, Debug)]
pub enum SerialTarget {
    /// A unix socket the caller connects to (see `Console::connect`).
    Socket(PathBuf),
    /// A pty, for `virsh console`.
    Pty,
}

/// The UEFI variable store.
#[derive(Clone, Debug)]
pub enum UefiVars {
    /// An existing store the guest keeps writing (an installed system's).
    Existing(PathBuf),
    /// A fresh copy of `template` at `path`, which libvirt makes when the
    /// domain starts (replacing what was there) and which stays afterwards.
    Fresh { template: PathBuf, path: PathBuf },
}

/// How the host handles the writable disks' flushes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiskCache {
    /// libvirt's own default: a flush by the guest is passed on to the host's
    /// disk (`fsync`). Right for a VM a person keeps.
    #[default]
    Default,
    /// `cache='unsafe'`, for disks that are thrown away after the run. A
    /// flush by the guest only reaches the host's page cache, so a guest that
    /// flushes a lot does not stall the host's disk (an NVMe stalled up to 30 s
    /// and tests timed out). QEMU still writes its qcow2 metadata and the
    /// guest's data to the page cache when the guest flushes; only the
    /// host-side `fsync` is skipped. Killing QEMU or the guest therefore loses
    /// nothing the guest wrote or flushed, and the host's page cache serves a
    /// later `qemu-img` or a next boot of the same file. Only a crash or power
    /// cut of the host can damage the disk, and then the run is lost anyway.
    Throwaway,
}

impl DiskCache {
    /// The `<driver>` attributes after `name='qemu'` for an image of `format`.
    fn driver_attrs(self, format: &str) -> String {
        match self {
            DiskCache::Default => format!("type='{format}'"),
            DiskCache::Throwaway => format!("type='{format}' cache='unsafe'"),
        }
    }
}

/// What a scenario VM consists of.
#[derive(Clone, Debug)]
pub struct DomainSpec {
    /// Domain name shown in Cockpit and `virsh list`, e.g. `levitate-install`.
    pub name: String,
    /// One line describing the VM, shown in Cockpit.
    pub title: String,
    pub memory_mib: u32,
    pub vcpus: u32,
    /// UEFI firmware (OVMF code).
    pub uefi_code: PathBuf,
    pub uefi_vars: UefiVars,
    /// The writable system disk, booted second when an ISO is attached.
    pub disk: Option<PathBuf>,
    /// More writable disks, never booted: `vdb`, `vdc`, ... in order.
    pub extra_disks: Vec<PathBuf>,
    /// How flushes to `disk` and `extra_disks` reach the host. The read-only
    /// media are not affected.
    pub disk_cache: DiskCache,
    /// An ISO booted first, as a CD.
    pub boot_iso: Option<PathBuf>,
    /// Images attached as CDs that are not booted.
    pub extra_cdroms: Vec<PathBuf>,
    /// Host port forwarded to the guest's SSH, on [`HOSTFWD_ADDRESS`].
    pub ssh_forward: Option<u16>,
    pub serial: SerialTarget,
    /// Everything the serial port prints, appended here.
    pub serial_log: PathBuf,
    /// Advertise S3 suspend-to-RAM to the guest (`<pm><suspend-to-mem
    /// enabled='yes'/></pm>`), with a screen that survives it
    /// ([`SUSPEND_SCREEN`]). Off unless a scenario suspends the domain: it
    /// changes what the guest may do.
    pub suspend_to_mem: bool,
}

impl DomainSpec {
    /// Guest memory in MiB and CPU count when the caller has no reason to differ.
    pub const DEFAULT_MEMORY_MIB: u32 = 4096;
    pub const DEFAULT_VCPUS: u32 = 4;
    /// Guest memory for a desktop system: a whole desktop session, and on a
    /// live boot a tmpfs of half the memory for its writes (docs/desktop.md:
    /// the prototypes ran in 4 GiB with no room to spare).
    pub const DESKTOP_MEMORY_MIB: u32 = 6144;

    /// The libvirt domain XML.
    pub fn xml(&self) -> Result<String> {
        let mut x = String::new();
        // QEMU's XML namespace, for [`SUSPEND_SCREEN`].
        let namespace = if self.suspend_to_mem {
            " xmlns:qemu='http://libvirt.org/schemas/domain/qemu/1.0'"
        } else {
            ""
        };
        let _ = writeln!(x, "<domain type='{}'{namespace}>", if kvm_available() { "kvm" } else { "qemu" });
        let _ = writeln!(x, "  <name>{}</name>", esc(&self.name));
        let _ = writeln!(x, "  <title>{}</title>", esc(&self.title));
        let _ = writeln!(x, "  <memory unit='MiB'>{}</memory>", self.memory_mib);
        let _ = writeln!(x, "  <vcpu>{}</vcpu>", self.vcpus);
        let _ = writeln!(x, "  <os>");
        let _ = writeln!(x, "    <type arch='x86_64' machine='q35'>hvm</type>");
        let _ = writeln!(
            x,
            "    <loader readonly='yes' secure='no' type='pflash' format='raw'>{}</loader>",
            esc_path(&self.uefi_code)
        );
        match &self.uefi_vars {
            UefiVars::Existing(path) => {
                let _ = writeln!(x, "    <nvram format='raw'>{}</nvram>", esc_path(path));
            }
            UefiVars::Fresh { template, path } => {
                let _ = writeln!(
                    x,
                    "    <nvram template='{}' format='raw'>{}</nvram>",
                    esc_path(template),
                    esc_path(path)
                );
            }
        }
        let _ = writeln!(x, "  </os>");
        let _ = writeln!(x, "  <features><acpi/><apic/><smm state='on'/></features>");
        if self.suspend_to_mem {
            let _ = writeln!(x, "  <pm><suspend-to-mem enabled='yes'/></pm>");
        }
        if kvm_available() {
            let _ = writeln!(x, "  <cpu mode='host-passthrough'/>");
        } else {
            // TCG's default CPU lacks instructions that Rocky's glibc needs.
            let _ = writeln!(x, "  <cpu mode='maximum'/>");
        }
        // A guest reboot ends the domain; the caller starts the next boot.
        let _ = writeln!(x, "  <on_poweroff>destroy</on_poweroff>");
        let _ = writeln!(x, "  <on_reboot>destroy</on_reboot>");
        let _ = writeln!(x, "  <on_crash>destroy</on_crash>");
        let _ = writeln!(x, "  <devices>");
        let _ = writeln!(x, "    <controller type='scsi' model='virtio-scsi'/>");

        let mut scsi_unit = 0;
        let mut scsi = |x: &mut String, device: &str, file: &Path, boot: Option<u32>| {
            let dev = format!("sd{}", (b'a' + scsi_unit as u8) as char);
            let _ = writeln!(x, "    <disk type='file' device='{device}'>");
            let _ = writeln!(x, "      <driver name='qemu' type='raw'/>");
            let _ = writeln!(x, "      <source file='{}'/>", esc_path(file));
            let _ = writeln!(x, "      <target dev='{dev}' bus='scsi'/>");
            let _ = writeln!(x, "      <readonly/>");
            if let Some(order) = boot {
                let _ = writeln!(x, "      <boot order='{order}'/>");
            }
            let _ = writeln!(x, "    </disk>");
            scsi_unit += 1;
        };
        let mut boot_order = 1;
        if let Some(iso) = &self.boot_iso {
            scsi(&mut x, "cdrom", iso, Some(boot_order));
            boot_order += 1;
        }
        for cdrom in &self.extra_cdroms {
            scsi(&mut x, "cdrom", cdrom, None);
        }
        if let Some(disk) = &self.disk {
            let _ = writeln!(x, "    <disk type='file' device='disk'>");
            let _ = writeln!(
                x,
                "      <driver name='qemu' {}/>",
                self.disk_cache.driver_attrs(disk_image_format(disk)?)
            );
            let _ = writeln!(x, "      <source file='{}'/>", esc_path(disk));
            let _ = writeln!(x, "      <target dev='vda' bus='virtio'/>");
            let _ = writeln!(x, "      <boot order='{boot_order}'/>");
            let _ = writeln!(x, "    </disk>");
        }
        for (index, disk) in self.extra_disks.iter().enumerate() {
            let dev = format!("vd{}", (b'b' + index as u8) as char);
            let _ = writeln!(x, "    <disk type='file' device='disk'>");
            let _ = writeln!(
                x,
                "      <driver name='qemu' {}/>",
                self.disk_cache.driver_attrs(disk_image_format(disk)?)
            );
            let _ = writeln!(x, "      <source file='{}'/>", esc_path(disk));
            let _ = writeln!(x, "      <target dev='{dev}' bus='virtio'/>");
            let _ = writeln!(x, "    </disk>");
        }

        let _ = writeln!(x, "    <interface type='user'>");
        let _ = writeln!(x, "      <backend type='passt'/>");
        let _ = writeln!(x, "      <model type='virtio'/>");
        if let Some(port) = self.ssh_forward {
            let _ = writeln!(x, "      <portForward proto='tcp' address='{HOSTFWD_ADDRESS}'>");
            let _ = writeln!(x, "        <range start='{port}' to='{GUEST_SSH_PORT}'/>");
            let _ = writeln!(x, "      </portForward>");
        }
        let _ = writeln!(x, "    </interface>");

        let log = format!("<log file='{}' append='on'/>", esc_path(&self.serial_log));
        match &self.serial {
            SerialTarget::Socket(path) => {
                let _ = writeln!(x, "    <serial type='unix'>");
                let _ = writeln!(x, "      <source mode='bind' path='{}'/>", esc_path(path));
                let _ = writeln!(x, "      {log}");
                let _ = writeln!(x, "      <target port='0'/>");
                let _ = writeln!(x, "    </serial>");
            }
            SerialTarget::Pty => {
                let _ = writeln!(x, "    <serial type='pty'>");
                let _ = writeln!(x, "      {log}");
                let _ = writeln!(x, "      <target port='0'/>");
                let _ = writeln!(x, "    </serial>");
            }
        }
        // The guest agent's port (recguest answers on it).
        let _ = writeln!(x, "    <channel type='unix'>");
        let _ = writeln!(x, "      <target type='virtio' name='org.qemu.guest_agent.0'/>");
        let _ = writeln!(x, "    </channel>");
        let _ = writeln!(x, "    <graphics type='vnc' port='-1' autoport='yes' listen='127.0.0.1'/>");
        // The scenarios' screenshots and the install screen's 240x67 console
        // assume 1920x1080; the live media no longer force a mode
        // (`video=`), so the VM's display asks for it instead.
        if self.suspend_to_mem {
            let _ = writeln!(x, "    <video><model type='none'/></video>");
        } else {
            let _ = writeln!(x, "    <video><model type='virtio'><resolution x='1920' y='1080'/></model></video>");
        }
        let _ = writeln!(x, "  </devices>");
        if self.suspend_to_mem {
            x.push_str(SUSPEND_SCREEN);
        }
        let _ = writeln!(x, "</domain>");
        Ok(x)
    }
}

/// The screen of a domain that suspends: QEMU's default virtio-vga is
/// conventional PCI, which S3 soft-resets, and Xorg then hangs after the wake.
/// A virtio-gpu-pci on a PCIe root port can be told not to reset. The port's
/// id, chassis and number stay clear of those libvirt gives its own ports.
const SUSPEND_SCREEN: &str = r#"  <qemu:commandline>
    <qemu:arg value='-vga'/>
    <qemu:arg value='none'/>
    <qemu:arg value='-device'/>
    <qemu:arg value='pcie-root-port,id=screen-port,bus=pcie.0,addr=0x10,port=31,chassis=31'/>
    <qemu:arg value='-device'/>
    <qemu:arg value='virtio-gpu-pci,bus=screen-port,id=video0,xres=1920,yres=1080,x-pcie-pm-no-soft-reset=on'/>
  </qemu:commandline>
"#;

/// A running transient domain; dropping it destroys the domain.
pub struct Domain {
    name: String,
    /// Leave the domain running when this handle is dropped.
    keep: bool,
}

impl Domain {
    /// Create the domain paused, so whoever reads the serial port can attach
    /// before the guest prints anything; [`resume`](Self::resume) starts it.
    /// A running domain of the same name (another run's, or one left in
    /// Cockpit) is an error, not something to kill.
    pub fn create_paused(spec: &DomainSpec) -> Result<Self> {
        if domain_exists(&spec.name)? {
            let info = virsh(URI, &["dominfo", &spec.name])?;
            if info.lines().any(|l| l.starts_with("Persistent:") && l.contains("yes")) {
                bail!(
                    "a defined libvirt domain is called '{}'; scenario VMs are transient and need the name (virsh -c {URI} undefine {})",
                    spec.name,
                    spec.name
                );
            }
            bail!(
                "libvirt domain '{}' is already running (another run of it, or one left in Cockpit); stop it first: virsh -c {URI} destroy {}",
                spec.name,
                spec.name
            );
        }
        if let SerialTarget::Socket(path) = &spec.serial {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
            }
            remove_if_present(path)?;
        }
        if let Some(parent) = spec.serial_log.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
        }
        if let UefiVars::Fresh { path, .. } = &spec.uefi_vars {
            remove_if_present(path)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
            }
        }
        let xml_file = tempfile::Builder::new()
            .prefix(&format!("{}-", spec.name))
            .suffix(".xml")
            .tempfile()
            .context("writing the domain XML")?;
        std::fs::write(xml_file.path(), spec.xml()?)?;
        virsh(URI, &["create", "--paused", &xml_file.path().to_string_lossy()])
            .with_context(|| format!("starting libvirt domain '{}' on {URI}", spec.name))?;
        Ok(Self {
            name: spec.name.clone(),
            keep: false,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The libvirt connection the domain runs on.
    pub fn uri(&self) -> &str {
        URI
    }

    pub fn resume(&self) -> Result<()> {
        virsh(URI, &["resume", "--", &self.name]).map(|_| ())
    }

    /// The domain still exists (running or paused).
    pub fn is_running(&self) -> Result<bool> {
        domain_exists(&self.name)
    }

    /// Wait for the guest to end the domain (a reboot or power-off).
    pub fn wait_for_shutdown(&self, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if !self.is_running()? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        bail!("libvirt domain '{}' did not shut down within {}s", self.name, timeout.as_secs())
    }

    /// Stop the domain now.
    pub fn destroy(&self) -> Result<()> {
        if self.is_running()? {
            virsh(URI, &["destroy", "--", &self.name])?;
        }
        Ok(())
    }

    /// Press one chord on the VM's keyboard, the way a person does: every key of
    /// `keys` (Linux key names, `KEY_ENTER`, `KEY_LEFTSHIFT`, `KEY_A`, ...) held
    /// together, then released (`virsh send-key --codeset linux`).
    pub fn send_keys(&self, keys: &[&str]) -> Result<()> {
        anyhow::ensure!(!keys.is_empty(), "send_keys needs at least one key");
        let mut args = vec!["send-key", self.name.as_str(), "--codeset", "linux"];
        args.extend_from_slice(keys);
        // The keys may spell a password: an error names "a key", never which one.
        run_virsh(URI, &args, &format!("send-key {} (a key)", self.name)).map(|_| ())
    }

    /// Type `text` on the VM's keyboard, one chord per character (US layout,
    /// shift for capitals and the shifted punctuation). A character no key
    /// types is an error before anything is pressed.
    pub fn type_text(&self, text: &str) -> Result<()> {
        let chords = text
            .chars()
            .enumerate()
            .map(|(i, c)| {
                key_chord(c).with_context(|| {
                    format!("no key of the US layout types a character of the text (character {})", i + 1)
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if chords.is_empty() {
            return Ok(());
        }
        let unsafe_name = self
            .name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | ';' | '\\'));
        if chords.len() == 1 || unsafe_name {
            for chord in chords {
                let keys: Vec<&str> = chord.iter().map(String::as_str).collect();
                self.send_keys(&keys)?;
            }
            return Ok(());
        }
        // Batch up to 32 chords into a single `virsh` invocation using `;`-separated
        // subcommands, avoiding one libvirt connection + fork/exec per character.
        for batch in chords.chunks(32) {
            let script = batch
                .iter()
                .map(|chord| {
                    format!(
                        "send-key {} --codeset linux {}",
                        self.name,
                        chord.join(" ")
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            run_virsh(
                URI,
                &[script.as_str()],
                &format!("send-key {} (text batch)", self.name),
            )?;
        }
        Ok(())
    }

    /// Save the VM's screen as a PNG at `path` (`virsh screenshot`).
    pub fn screenshot(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating '{}'", parent.display()))?;
        }
        let file = path.to_string_lossy();
        virsh(URI, &["screenshot", &self.name, &file, "--screen", "0"]).map(|_| ())
    }

    /// Let go of the domain without stopping it: it keeps running (for
    /// Cockpit) until the guest powers off or someone destroys it.
    pub fn keep_running(mut self) {
        self.keep = true;
    }
}

impl Drop for Domain {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(err) = self.destroy() {
            eprintln!(
                "warning: could not stop libvirt domain '{}' ({err:#}); stop it with: virsh -c {URI} destroy {}",
                self.name, self.name
            );
        }
    }
}

/// The Linux key names that type `c` on a US keyboard: the key, with
/// `KEY_LEFTSHIFT` first when it needs shift.
fn key_chord(c: char) -> Option<Vec<String>> {
    const PLAIN: &[(char, &str)] = &[
        (' ', "KEY_SPACE"), ('\n', "KEY_ENTER"), ('\t', "KEY_TAB"), ('-', "KEY_MINUS"), ('=', "KEY_EQUAL"),
        ('[', "KEY_LEFTBRACE"), (']', "KEY_RIGHTBRACE"), (';', "KEY_SEMICOLON"), ('\'', "KEY_APOSTROPHE"),
        ('`', "KEY_GRAVE"), ('\\', "KEY_BACKSLASH"), (',', "KEY_COMMA"), ('.', "KEY_DOT"), ('/', "KEY_SLASH"),
    ];
    const SHIFTED: &[(char, &str)] = &[
        ('_', "KEY_MINUS"), ('+', "KEY_EQUAL"), ('{', "KEY_LEFTBRACE"), ('}', "KEY_RIGHTBRACE"),
        (':', "KEY_SEMICOLON"), ('"', "KEY_APOSTROPHE"), ('~', "KEY_GRAVE"), ('|', "KEY_BACKSLASH"),
        ('<', "KEY_COMMA"), ('>', "KEY_DOT"), ('?', "KEY_SLASH"), ('!', "KEY_1"), ('@', "KEY_2"),
        ('#', "KEY_3"), ('$', "KEY_4"), ('%', "KEY_5"), ('^', "KEY_6"), ('&', "KEY_7"), ('*', "KEY_8"),
        ('(', "KEY_9"), (')', "KEY_0"),
    ];
    let shift = || "KEY_LEFTSHIFT".to_string();
    if c.is_ascii_lowercase() || c.is_ascii_digit() {
        return Some(vec![format!("KEY_{}", c.to_ascii_uppercase())]);
    }
    if c.is_ascii_uppercase() {
        return Some(vec![shift(), format!("KEY_{c}")]);
    }
    if let Some((_, key)) = PLAIN.iter().find(|(k, _)| *k == c) {
        return Some(vec![key.to_string()]);
    }
    SHIFTED.iter().find(|(k, _)| *k == c).map(|(_, key)| vec![shift(), key.to_string()])
}

/// Whether domain `name` exists on [`URI`]; an error when libvirt cannot say.
fn domain_exists(name: &str) -> Result<bool> {
    let mut command = Command::new("virsh");
    command.args(["-c", URI, "domstate", "--", name]);
    let out = output_within(command, VIRSH_TIMEOUT, &format!("virsh domstate {name}"))?;
    if out.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("failed to get domain") || stderr.contains("Domain not found") {
        return Ok(false);
    }
    bail!("virsh -c {URI} domstate {name} failed: {}", stderr.trim())
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(err).with_context(|| format!("removing '{}'", path.display()))
        }
        _ => Ok(()),
    }
}

/// How long one `virsh` call may take before it is stopped and counts as failed.
pub const VIRSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Run `virsh -c uri args...` and return its output.
pub fn virsh(uri: &str, args: &[&str]) -> Result<String> {
    run_virsh(uri, args, &args.join(" "))
}

/// [`virsh`], with `shown` in place of the arguments in its errors.
fn run_virsh(uri: &str, args: &[&str], shown: &str) -> Result<String> {
    let mut command = Command::new("virsh");
    command.arg("-c").arg(uri).args(args);
    let out = output_within(command, VIRSH_TIMEOUT, &format!("virsh {shown}"))?;
    if !out.status.success() {
        bail!("virsh {shown} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Run `command` (stdin closed) and collect its output, killing it after `timeout`.
fn output_within(mut command: Command, timeout: std::time::Duration, what: &str) -> Result<std::process::Output> {
    use std::io::Read;
    // Callers read virsh's words ("Domain not found", "Persistent: yes"),
    // which it translates to the host's language otherwise.
    let mut child = command
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {what} (is libvirt installed?)"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().with_context(|| format!("waiting for {what}"))? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{what} did not finish within {}s and was stopped; is libvirtd answering?", timeout.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    Ok(std::process::Output {
        status,
        stdout: out_reader.join().unwrap_or_default(),
        stderr: err_reader.join().unwrap_or_default(),
    })
}

/// Per-user runtime directory for sockets, serial transcripts and temporary
/// UEFI variable stores (unix socket paths must stay short).
pub fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("scenario-vm")
}

/// Whether VMs run under KVM; without `/dev/kvm` libvirt runs them under
/// TCG emulation, several times slower.
pub fn kvm_available() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

fn esc_path(path: &Path) -> String {
    esc(&path.to_string_lossy())
}
