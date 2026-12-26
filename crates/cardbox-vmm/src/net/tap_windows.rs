//! The host's TAP network adapter on Windows, for host-only and bridged
//! networking.
//!
//! CardBox bundles OpenVPN's `tap-windows6` driver (a virtual Ethernet
//! adapter, signed by Microsoft; not a VPN). The first time a host-only or
//! bridged network is used, the driver is installed and one adapter named
//! `CardBox` is created, which needs administrator rights once (a UAC prompt).
//! After that CardBox reads and writes raw Ethernet frames on the adapter
//! through its device handle, so the guest sits on the same segment as the
//! host (host-only) or, with the adapter joined to a Windows bridge with the
//! physical card, the local network (bridged).
//!
//! Nothing here is a driver of ours: the bytes under `host-drivers/` are the
//! signed files from the official OpenVPN release, installed with Microsoft's
//! `devcon`, and the adapter is configured with the in-box `netsh`.

#![cfg(windows)]

use std::ffi::c_void;
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING,
    ReadFile, WriteFile,
};
use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::PCWSTR;

/// The adapter CardBox creates and reuses.
const ADAPTER: &str = "CardBox";

/// `TAP_WIN_IOCTL_SET_MEDIA_STATUS`: `CTL_CODE(FILE_DEVICE_UNKNOWN, 6,
/// METHOD_BUFFERED, FILE_ANY_ACCESS)` = `(0x22<<16)|(6<<2)`.
const TAP_IOCTL_SET_MEDIA_STATUS: u32 = 0x0022_0018;

/// The signed driver files for the host's architecture, from `host-drivers/`.
mod driver {
    #[cfg(target_arch = "x86_64")]
    const A: &str = "amd64";
    #[cfg(target_arch = "x86")]
    const A: &str = "i386";
    #[cfg(target_arch = "aarch64")]
    const A: &str = "arm64";
    pub const ARCH: &str = A;

    macro_rules! file {
        ($name:literal) => {{
            #[cfg(target_arch = "x86_64")]
            {
                include_bytes!(concat!(
                    "../../../../host-drivers/tap-windows6/amd64/",
                    $name
                ))
            }
            #[cfg(target_arch = "x86")]
            {
                include_bytes!(concat!("../../../../host-drivers/tap-windows6/i386/", $name))
            }
            #[cfg(target_arch = "aarch64")]
            {
                include_bytes!(concat!(
                    "../../../../host-drivers/tap-windows6/arm64/",
                    $name
                ))
            }
        }};
    }

    pub const SYS: &[u8] = file!("tap0901.sys");
    pub const CAT: &[u8] = file!("tap0901.cat");
    pub const INF: &[u8] = file!("OemVista.inf");
    pub const DEVCON: &[u8] = file!("devcon.exe");
}

/// How the TAP adapter is attached to the host.
pub enum Mode {
    /// An isolated host IP on the adapter; the guest reaches only the host and
    /// its peers.
    HostOnly { ip: Ipv4Addr, prefix: u8 },
    /// The adapter joined to a Windows bridge with the physical card, so the
    /// guest sits on the local network.
    Bridged,
}

/// A configured TAP adapter.
pub struct Adapter {
    pub guid: String,
    pub name: String,
    pub if_index: u32,
}

/// Lays the signed driver files out in a private folder and returns it.
fn extract_driver() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("CardBox")
        .join(format!("tap-{}", driver::ARCH));
    std::fs::create_dir_all(&base)?;
    std::fs::write(base.join("tap0901.sys"), driver::SYS)?;
    std::fs::write(base.join("tap0901.cat"), driver::CAT)?;
    std::fs::write(base.join("OemVista.inf"), driver::INF)?;
    std::fs::write(base.join("devcon.exe"), driver::DEVCON)?;
    Ok(base)
}

/// Runs `script` as administrator (one UAC prompt when CardBox is not already
/// elevated) and returns what the script wrote to its result file. The script
/// is given `$Result`, the path to write back to.
fn run_elevated(script: &str) -> io::Result<String> {
    let dir = std::env::temp_dir();
    let stamp = format!("{}-{}", std::process::id(), now_millis());
    let ps1 = dir.join(format!("cardbox-tap-{stamp}.ps1"));
    let result = dir.join(format!("cardbox-tap-{stamp}.out"));
    let full = format!("$Result = {:?}\n{script}", result.to_string_lossy());
    std::fs::write(&ps1, full)?;

    // Start-Process -Verb RunAs elevates; when already elevated it runs with no
    // prompt. -Wait blocks; -PassThru gives the exit code.
    let launcher = format!(
        "$p = Start-Process powershell -Verb RunAs -WindowStyle Hidden -Wait -PassThru \
         -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File',{:?}; exit $p.ExitCode",
        ps1.to_string_lossy()
    );
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
        .status()?;
    let out = std::fs::read_to_string(&result).unwrap_or_default();
    let _ = std::fs::remove_file(&ps1);
    let _ = std::fs::remove_file(&result);
    if !status.success() {
        return Err(io::Error::other(format!(
            "the elevated step failed (exit {:?}); the UAC prompt may have been declined",
            status.code()
        )));
    }
    Ok(out)
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// What a non-elevated query found about the `CardBox` adapter.
struct Found {
    guid: String,
    name: String,
    if_index: u32,
    ipv4: Vec<Ipv4Addr>,
}

/// Looks up the `CardBox` adapter without elevation. `None` if it is not there.
fn find_adapter() -> Option<Found> {
    let ps = format!(
        "$a = Get-NetAdapter -IncludeHidden -Name '{ADAPTER}' -ErrorAction SilentlyContinue; \
         if (-not $a) {{ return }}; \
         $ips = @(Get-NetIPAddress -InterfaceAlias '{ADAPTER}' -AddressFamily IPv4 -ErrorAction SilentlyContinue \
         | ForEach-Object {{ $_.IPAddress }}) -join ','; \
         Write-Output \"$($a.InterfaceGuid)`t$($a.Name)`t$($a.ifIndex)`t$ips\""
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains('\t'))?;
    let mut p = line.split('\t');
    let guid = p.next().unwrap_or_default().trim().to_string();
    let name = p.next().unwrap_or(ADAPTER).trim().to_string();
    let if_index = p.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
    let ipv4 = p
        .next()
        .unwrap_or("")
        .split(',')
        .filter_map(|x| x.trim().parse().ok())
        .collect();
    if guid.is_empty() {
        return None;
    }
    Some(Found {
        guid,
        name,
        if_index,
        ipv4,
    })
}

/// Ensures the `CardBox` TAP adapter exists, installing the driver the first
/// time, and configures it for `mode`. Returns the adapter.
///
/// When the adapter is already set up for `mode` (host-only with the right
/// address), this needs no administrator rights: it only reads the adapter.
/// The one-time install and the configuration do need them (a UAC prompt).
pub fn ensure(mode: &Mode) -> io::Result<Adapter> {
    // Fast path: host-only is ready as soon as the adapter carries its address,
    // which a plain user can check and use without elevation.
    if let Mode::HostOnly { ip, .. } = mode {
        if let Some(f) = find_adapter() {
            if f.ipv4.contains(ip) {
                log::info!("TAP adapter '{}' already set for host-only ({ip})", f.name);
                return Ok(Adapter {
                    guid: f.guid,
                    name: f.name,
                    if_index: f.if_index,
                });
            }
        }
    }
    let dir = extract_driver()?;
    let dir = dir.to_string_lossy().replace('\'', "''");
    // PowerShell that (idempotently) creates the adapter, then configures it.
    let create = format!(
        r#"$ErrorActionPreference = 'Stop'
$name = '{ADAPTER}'
$ad = Get-NetAdapter -IncludeHidden -Name $name -ErrorAction SilentlyContinue
if (-not $ad) {{
    $before = @(Get-NetAdapter -IncludeHidden | Where-Object {{ $_.InterfaceDescription -like 'TAP-Windows Adapter V9*' }} | ForEach-Object {{ $_.InterfaceGuid }})
    Push-Location '{dir}'
    & .\devcon.exe install OemVista.inf tap0901 | Out-Null
    Pop-Location
    Start-Sleep -Milliseconds 1500
    $all = @(Get-NetAdapter -IncludeHidden | Where-Object {{ $_.InterfaceDescription -like 'TAP-Windows Adapter V9*' }})
    $new = $all | Where-Object {{ $before -notcontains $_.InterfaceGuid }} | Select-Object -First 1
    if (-not $new) {{ $new = $all | Select-Object -First 1 }}
    if (-not $new) {{ throw 'the TAP adapter was not created' }}
    Rename-NetAdapter -Name $new.Name -NewName $name
}}
Enable-NetAdapter -Name $name -Confirm:$false -ErrorAction SilentlyContinue
"#
    );
    let configure = match mode {
        Mode::HostOnly { ip, prefix } => format!(
            r#"cmd /c 'netsh bridge destroy >nul 2>nul'
Set-NetIPInterface -InterfaceAlias $name -Dhcp Disabled -ErrorAction SilentlyContinue
Get-NetIPAddress -InterfaceAlias $name -AddressFamily IPv4 -ErrorAction SilentlyContinue | Remove-NetIPAddress -Confirm:$false -ErrorAction SilentlyContinue
New-NetIPAddress -InterfaceAlias $name -IPAddress '{ip}' -PrefixLength {prefix} -ErrorAction SilentlyContinue | Out-Null
"#
        ),
        Mode::Bridged => String::from(
            r#"$phys = Get-NetAdapter -Physical | Where-Object { $_.Status -eq 'Up' } |
    Sort-Object -Property @{Expression={ if (Get-NetRoute -InterfaceIndex $_.ifIndex -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue) {0} else {1} }}, ifIndex |
    Select-Object -First 1
if (-not $phys) { throw 'no active physical network card to bridge with' }
$tap = Get-NetAdapter -IncludeHidden -Name $name
cmd /c 'netsh bridge destroy >nul 2>nul'
netsh bridge create $($phys.ifIndex) $($tap.ifIndex) | Out-Null
"#,
        ),
    };
    let tail = format!(
        r#"$ad = Get-NetAdapter -IncludeHidden -Name '{ADAPTER}'
"$($ad.InterfaceGuid)`t$($ad.Name)`t$($ad.ifIndex)" | Out-File -Encoding ASCII -NoNewline $Result
"#
    );
    let out = run_elevated(&format!("{create}{configure}{tail}"))?;
    let out = out.trim();
    let mut parts = out.split('\t');
    let guid = parts.next().unwrap_or_default().trim().to_string();
    let name = parts.next().unwrap_or(ADAPTER).trim().to_string();
    let if_index = parts
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    if guid.is_empty() {
        return Err(io::Error::other("could not read back the TAP adapter"));
    }
    log::info!("TAP adapter '{name}' ready ({guid}, ifIndex {if_index})");
    Ok(Adapter {
        guid,
        name,
        if_index,
    })
}

/// Removes the Windows bridge CardBox may have created (bridged mode). Best
/// effort: used when the last bridged machine stops, to restore the host's
/// network to how it was.
pub fn destroy_bridge() {
    let _ = std::process::Command::new("netsh")
        .args(["bridge", "destroy"])
        .status();
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An open TAP device: raw Ethernet frames go in and out of it. One handle is
/// shared by the reader and writer threads, each with its own event, which the
/// OS allows for overlapped reads and writes on the same handle.
pub struct Tap {
    handle: HANDLE,
    read_ev: HANDLE,
    write_ev: HANDLE,
}

// The handle and events are used by two threads, read by one and written by
// the other, never the same operation from both.
unsafe impl Send for Tap {}
unsafe impl Sync for Tap {}

impl Tap {
    /// Opens the adapter with the given instance GUID and reports media up.
    pub fn open(guid: &str) -> io::Result<Tap> {
        let path = wide(&format!(r"\\.\Global\{guid}.tap"));
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ.0 | GENERIC_WRITE.0) as _,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_SYSTEM | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .map_err(io::Error::other)?;

        // Tell the driver the cable is plugged in.
        let on: u32 = 1;
        let mut ret = 0u32;
        unsafe {
            DeviceIoControl(
                handle,
                TAP_IOCTL_SET_MEDIA_STATUS,
                Some(&on as *const u32 as *const c_void),
                size_of::<u32>() as u32,
                Some(&on as *const u32 as *const c_void as *mut c_void),
                size_of::<u32>() as u32,
                Some(&mut ret),
                None,
            )
        }
        .map_err(io::Error::other)?;

        let read_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(io::Error::other)?;
        let write_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(io::Error::other)?;
        Ok(Tap {
            handle,
            read_ev,
            write_ev,
        })
    }

    /// Reads one frame from the host into `buf`, blocking until one arrives.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut ov = OVERLAPPED::default();
        ov.hEvent = self.read_ev;
        let r = unsafe { ReadFile(self.handle, Some(buf), None, Some(&mut ov)) };
        complete(self.handle, &mut ov, self.read_ev, r)
    }

    /// Writes one frame to the host.
    pub fn send(&self, frame: &[u8]) -> io::Result<()> {
        let mut ov = OVERLAPPED::default();
        ov.hEvent = self.write_ev;
        let r = unsafe { WriteFile(self.handle, Some(frame), None, Some(&mut ov)) };
        complete(self.handle, &mut ov, self.write_ev, r).map(|_| ())
    }
}

/// Waits for an overlapped read or write to finish and reports how many bytes
/// it moved.
fn complete(
    handle: HANDLE,
    ov: &mut OVERLAPPED,
    event: HANDLE,
    started: windows::core::Result<()>,
) -> io::Result<usize> {
    match started {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => unsafe {
            WaitForSingleObject(event, INFINITE);
        },
        Err(e) => return Err(io::Error::other(e)),
    }
    let mut moved = 0u32;
    unsafe { GetOverlappedResult(handle, ov, &mut moved, true) }.map_err(io::Error::other)?;
    Ok(moved as usize)
}

impl Drop for Tap {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.read_ev);
            let _ = CloseHandle(self.write_ev);
        }
    }
}
