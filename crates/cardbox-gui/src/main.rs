//! CardBox Manager: Slint GUI.
//!
//! Each machine runs in its own `cardbox-vm` window process (like
//! VirtualBox's VirtualBoxVM): a crashing VM cannot take the manager down,
//! and hypervisors that allow one VM per process (WHP) can run several.
//! The child's stdout/stderr feed the console tab and its stdin carries
//! keyboard input to the guest's serial port.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod arm_vms;
mod lang;
mod settings;
mod update;

use anyhow::{bail, Context, Result};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use arm_vms::VmManager;
use cardbox_core::disk::{self, DiskFormat};
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use cardbox_core::VmManager;
use cardbox_core::{Accel, DiskAttachment, NetAttachment, NicModel, VmConfig};
use lang::{tr, ts};
use slint::{
    ComponentHandle, ModelRc, SharedString, StandardListViewItem, Timer, TimerMode, VecModel,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

const CONSOLE_LIMIT: usize = 256 * 1024;

#[derive(Default)]
struct Console {
    text: String,
    dirty: bool,
    backend: String,
}

impl Console {
    fn push(&mut self, s: &str) {
        self.text.push_str(s);
        if self.text.len() > CONSOLE_LIMIT {
            let mut cut = self.text.len() - CONSOLE_LIMIT;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
        }
        if self.backend.is_empty() {
            if let Some(i) = self.text.find("with backend ") {
                let rest = &self.text[i + 13..];
                self.backend = rest.split_whitespace().next().unwrap_or("").to_string();
            }
        }
        self.dirty = true;
    }
}

struct RunningVm {
    child: Child,
    stdin: Option<ChildStdin>,
}

struct State {
    manager: VmManager,
    vms: Vec<VmConfig>,
    running: HashMap<String, RunningVm>,
    consoles: HashMap<String, Arc<Mutex<Console>>>,
    shown_console: Option<String>,
    /// The settings page's copy of the selected machine.
    draft: Option<settings::Draft>,
    /// The machines and whether each runs, as last shown, and when the
    /// folder is next checked for changes made outside the manager.
    seen: Vec<(String, bool)>,
    next_check: std::time::Instant,
}

/// The VM window program, next to this executable.
fn vm_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let path = exe
        .parent()
        .context("no executable folder")?
        .join(format!("cardbox-vm{}", std::env::consts::EXE_SUFFIX));
    if !path.is_file() {
        bail!(
            "{} not found: build it with `cargo build -p cardbox-gui`",
            path.display()
        );
    }
    Ok(path)
}

fn accel_label(a: Accel) -> &'static str {
    match a {
        Accel::Auto => ts!(
            "Automatica (hardware se disponibile)",
            "Automatic (hardware if available)"
        ),
        Accel::Hw => ts!("Solo hardware", "Hardware only"),
        Accel::Interp => ts!("Interprete software", "Software interpreter"),
    }
}

fn human(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

impl State {
    /// Some machine is on, started here or elsewhere.
    fn any_running(&self) -> bool {
        self.vms.iter().any(|v| self.is_running(&v.name))
    }

    fn is_running(&self, name: &str) -> bool {
        self.running.contains_key(name) || self.manager.is_running(name)
    }

    fn console(&mut self, name: &str) -> Arc<Mutex<Console>> {
        self.consoles.entry(name.to_string()).or_default().clone()
    }

    fn item(&self, cfg: &VmConfig) -> VmItem {
        let running = self.is_running(&cfg.name);
        let saved = self.manager.has_saved_state(&cfg.name);
        let disks = if cfg.disks.is_empty() {
            ts!("nessuno", "none").to_string()
        } else {
            cfg.disks
                .iter()
                .map(|d| {
                    let path = self.manager.resolve_disk(cfg, &d.path);
                    let slot = lang::place(cfg.storage.slot_name(d.slot));
                    match disk::open_disk(&path, true) {
                        Ok(img) => tr!(
                            "{slot}: {} ({}, {} virtuali, {} usati)",
                            "{slot}: {} ({}, {} virtual, {} used)",
                            path.file_name().unwrap_or_default().to_string_lossy(),
                            img.format(),
                            human(img.sector_count() * disk::SECTOR_SIZE as u64),
                            human(img.allocated_bytes())
                        ),
                        Err(e) => tr!(
                            "{slot}: {} (non disponibile: {e})",
                            "{slot}: {} (not available: {e})",
                            path.display()
                        ),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let disks = match &cfg.cdrom {
            Some(iso) => {
                let cd = format!(
                    "{}: {}",
                    lang::place(cfg.storage.slot_name(2)),
                    iso.file_name().unwrap_or_default().to_string_lossy()
                );
                if cfg.disks.is_empty() {
                    cd
                } else {
                    format!("{disks}\n{cd}")
                }
            }
            None => disks,
        };
        let network = cfg
            .network
            .iter()
            .enumerate()
            .filter(|(_, n)| n.enabled)
            .map(|(i, n)| {
                let att = match n.attachment {
                    NetAttachment::Nat => "NAT".to_string(),
                    NetAttachment::None => ts!("non connessa", "not connected").to_string(),
                    NetAttachment::Internal => tr!(
                        "rete interna '{}'",
                        "internal network '{}'",
                        n.internal_network
                    ),
                    NetAttachment::NatNetwork => {
                        tr!("rete NAT '{}'", "NAT network '{}'", n.internal_network)
                    }
                    NetAttachment::HostOnly => {
                        tr!("solo host '{}'", "host-only '{}'", n.internal_network)
                    }
                    NetAttachment::Bridged => {
                        tr!("con ponte '{}'", "bridged '{}'", n.internal_network)
                    }
                };
                let model = match n.model {
                    NicModel::E1000 => "Intel PRO/1000 MT",
                    NicModel::Virtio => "virtio-net",
                };
                tr!(
                    "Scheda {}: {model} ({att}, {})",
                    "Adapter {}: {model} ({att}, {})",
                    i + 1,
                    n.mac
                )
            })
            .collect::<Vec<_>>();
        let network = if network.is_empty() {
            ts!("disabilitata", "disabled").to_string()
        } else {
            network.join("\n")
        };
        let backend = self
            .consoles
            .get(&cfg.name)
            .filter(|_| running)
            .map(|c| c.lock().unwrap().backend.clone())
            .unwrap_or_default();
        VmItem {
            name: cfg.name.as_str().into(),
            uuid: cfg.uuid.to_string().into(),
            os: cfg.os_type.as_str().into(),
            state: if running {
                ts!("In esecuzione", "Running")
            } else if saved {
                ts!("Salvata", "Saved")
            } else {
                ts!("Spenta", "Off")
            }
            .into(),
            running,
            saved,
            memory: cfg.memory_mb as i32,
            cpus: cfg.cpus as i32,
            accel: accel_label(cfg.accel).into(),
            backend: backend.into(),
            disks: disks.into(),
            network: network.into(),
            vram: cfg.display.vram_mb as i32,
            resolution: match cfg.display.resolution {
                Some(r) => r.to_string(),
                None => tr!(
                    "Automatica ({})",
                    "Automatic ({})",
                    cardbox_core::Resolution::DEFAULT
                ),
            }
            .into(),
            usb: if cfg.usb_tablet {
                ts!("tablet USB", "USB tablet")
            } else {
                ts!("nessun dispositivo", "no device")
            }
            .into(),
            description: cfg.description.as_str().into(),
            folder: self.manager.vm_dir(&cfg.name).display().to_string().into(),
            snapshots: cfg.snapshots.len() as i32,
        }
    }

    fn selected<'a>(&'a self, ui: &AppWindow) -> Option<&'a VmConfig> {
        usize::try_from(ui.get_selected())
            .ok()
            .and_then(|i| self.vms.get(i))
    }

    fn selected_index(&self, i: i32) -> Result<VmConfig> {
        usize::try_from(i)
            .ok()
            .and_then(|i| self.vms.get(i))
            .cloned()
            .context(ts!("nessuna macchina selezionata", "no machine selected"))
    }

    /// The machines in the folder and whether each runs.
    fn snapshot(&self) -> Vec<(String, bool)> {
        let names = self.manager.list().unwrap_or_default();
        names
            .into_iter()
            .map(|c| {
                let running = self.is_running(&c.name);
                (c.name, running)
            })
            .collect()
    }

    /// Machines created, deleted, started or stopped outside this manager
    /// (from the command line, or a VM window opened on its own) show up
    /// within a couple of seconds: reloads when the folder has changed.
    fn check_outside(&mut self, ui: &AppWindow) {
        let now = std::time::Instant::now();
        if now < self.next_check {
            return;
        }
        self.next_check = now + Duration::from_secs(2);
        if self.snapshot() != self.seen {
            self.reload(ui, None);
        }
    }

    /// Reloads the machine list, keeping the selection on the same name.
    fn reload(&mut self, ui: &AppWindow, select: Option<&str>) {
        let keep = select
            .map(str::to_string)
            .or_else(|| self.selected(ui).map(|c| c.name.clone()));
        match self.manager.list() {
            Ok(v) => self.vms = v,
            Err(e) => status(
                ui,
                &tr!(
                    "Impossibile leggere le macchine: {e}",
                    "Cannot read the machines: {e}"
                ),
                true,
            ),
        }
        self.seen = self
            .vms
            .iter()
            .map(|c| (c.name.clone(), self.is_running(&c.name)))
            .collect();
        let items: Vec<VmItem> = self.vms.iter().map(|c| self.item(c)).collect();
        ui.set_vms(ModelRc::new(VecModel::from(items)));
        let idx = keep
            .and_then(|n| self.vms.iter().position(|c| c.name == n))
            .map(|i| i as i32)
            .unwrap_or(if self.vms.is_empty() { -1 } else { 0 });
        let changed = idx != ui.get_selected();
        ui.set_selected(idx);
        if changed || select.is_some() {
            self.on_selected(ui);
        } else {
            self.fill_snapshots(ui);
            // A machine that started or stopped locks or unlocks its settings.
            let locked = self.selected(ui).is_some_and(|c| self.is_running(&c.name));
            ui.global::<Settings>().set_locked(locked);
        }
    }

    fn fill_snapshots(&self, ui: &AppWindow) {
        let items: Vec<StandardListViewItem> = self
            .selected(ui)
            .map(|c| {
                c.snapshots
                    .iter()
                    .map(|s| {
                        let mut text = if s.description.is_empty() {
                            s.name.clone()
                        } else {
                            format!("{} — {}", s.name, s.description)
                        };
                        if s.running {
                            text.push_str(ts!("   (macchina accesa)", "   (machine on)"));
                        }
                        StandardListViewItem::from(SharedString::from(text))
                    })
                    .collect()
            })
            .unwrap_or_default();
        ui.set_snapshot_items(ModelRc::new(VecModel::from(items)));
    }

    /// Loads the settings form and the console of the selected machine.
    fn on_selected(&mut self, ui: &AppWindow) {
        let Some(cfg) = self.selected(ui).cloned() else {
            self.shown_console = None;
            ui.set_console_text("".into());
            return;
        };
        let draft = settings::Draft::new(&cfg);
        settings::load(ui, &self.manager, &draft, self.is_running(&cfg.name));
        self.draft = Some(draft);
        self.fill_snapshots(ui);
        let console = self.console(&cfg.name);
        let mut c = console.lock().unwrap();
        ui.set_console_text(c.text.as_str().into());
        c.dirty = false;
        ui.set_console_running(self.running.contains_key(&cfg.name));
        self.shown_console = Some(cfg.name);
    }

    fn start(&mut self, cfg: &VmConfig) -> Result<()> {
        if self.is_running(&cfg.name) {
            bail!(tr!(
                "'{}' è già in esecuzione",
                "'{}' is already running",
                cfg.name
            ));
        }
        let mut cmd = Command::new(vm_path()?);
        cmd.arg("--home").arg(self.manager.home()).arg(&cfg.name);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(arm) = self.manager.arm_command(&cfg.name, vm_path()?)? {
            cmd = arm;
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().context(ts!(
            "impossibile avviare il processo della VM",
            "cannot start the process of the machine"
        ))?;
        let console = self.console(&cfg.name);
        {
            let mut c = console.lock().unwrap();
            c.backend.clear();
            if !c.text.is_empty() {
                c.push("\n");
            }
        }
        for stream in [
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let console = console.clone();
            std::thread::spawn(move || pump(stream, console));
        }
        let stdin = child.stdin.take();
        self.running
            .insert(cfg.name.clone(), RunningVm { child, stdin });
        Ok(())
    }

    fn stop(&mut self, name: &str) -> Result<()> {
        match self.running.get_mut(name) {
            // Like VirtualBox "Power off": pulls the virtual power plug.
            Some(vm) => vm.child.kill().context(ts!(
                "impossibile spegnere la VM",
                "cannot power the machine off"
            )),
            None if self.manager.is_running(name) => {
                bail!(tr!(
                    "'{name}' è stata avviata fuori da CardBox Manager: spegnila da lì",
                    "'{name}' was started outside CardBox Manager: power it off from there"
                ))
            }
            None => bail!(tr!(
                "'{name}' non è in esecuzione",
                "'{name}' is not running"
            )),
        }
    }

    /// Collects machines whose process ended. Returns status messages.
    fn reap(&mut self) -> Vec<String> {
        let mut done = Vec::new();
        for (name, vm) in &mut self.running {
            if let Ok(Some(st)) = vm.child.try_wait() {
                done.push((name.clone(), st));
            }
        }
        done.into_iter()
            .map(|(name, st)| {
                self.running.remove(&name);
                let msg = match st.code() {
                    Some(0) => tr!("'{name}' si è spenta.", "'{name}' powered off."),
                    Some(c) => tr!(
                        "'{name}' si è spenta (codice {c}).",
                        "'{name}' powered off (code {c})."
                    ),
                    None => tr!("'{name}' è stata spenta.", "'{name}' was powered off."),
                };
                self.console(&name)
                    .lock()
                    .unwrap()
                    .push(&format!("\n[CardBox Manager] {msg}\n"));
                msg
            })
            .collect()
    }
}

fn pump(mut stream: Box<dyn Read + Send>, console: Arc<Mutex<Console>>) {
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    while let Ok(n) = stream.read(&mut buf) {
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        // Keep an incomplete UTF-8 sequence for the next read.
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => pending.len(),
        };
        let text = String::from_utf8_lossy(&pending[..valid])
            .replace("\r\n", "\n")
            .replace('\r', "");
        console.lock().unwrap().push(&text);
        pending.drain(..valid);
    }
}

fn status(ui: &AppWindow, msg: &str, error: bool) {
    ui.set_status_text(msg.into());
    ui.set_status_error(error);
}

fn report(ui: &AppWindow, r: Result<String>) {
    match r {
        Ok(msg) => status(ui, &msg, false),
        Err(e) => status(ui, &tr!("Errore: {e:#}", "Error: {e:#}"), true),
    }
}

fn create_vm(
    m: &VmManager,
    name: &str,
    memory: i32,
    cpus: i32,
    disk_mb: i32,
    demo: bool,
) -> Result<String> {
    let mut cfg = VmConfig::new(name.trim());
    cfg.memory_mb = memory.max(1) as u32;
    cfg.cpus = cpus.max(1) as u32;
    if demo {
        cfg.os_type = "CardBox demo".into();
        cfg.description = ts!(
            "Settore di boot demo: console seriale + lettura disco ATA",
            "Demo boot sector: serial console + ATA disk read"
        )
        .into();
    }
    let mut cfg = m.create(cfg)?;
    let file = if demo {
        Some(("demo.cbd".to_string(), 16u64))
    } else if disk_mb > 0 {
        Some((format!("{}.cbd", cfg.name), disk_mb as u64))
    } else {
        None
    };
    if let Some((file, size)) = file {
        let path = m.vm_dir(&cfg.name).join(&file);
        let size = size * 1024 * 1024;
        let r = if demo {
            cardbox_vmm::demo::write_demo_disk(&path, size, DiskFormat::Cbd).map_err(Into::into)
        } else {
            disk::create_disk(&path, size, DiskFormat::Cbd)
                .map(|_| ())
                .map_err(Into::into)
        };
        if let Err(e) = r {
            let _ = m.delete(&cfg.name);
            return Err(e);
        }
        cfg.disks.push(DiskAttachment {
            slot: 0,
            path: file.into(),
        });
        m.save(&cfg)?;
    }
    Ok(tr!(
        "Macchina '{}' creata.",
        "Machine '{}' created.",
        cfg.name
    ))
}

fn host_info() -> String {
    tr!(
        "{}-{} · una VM per processo",
        "{}-{} · one VM per process",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn main() -> Result<()> {
    let manager = VmManager::from_env().context(ts!(
        "impossibile aprire la cartella delle macchine",
        "cannot open the folder of the machines"
    ))?;
    lang::load(manager.home());
    let ui = AppWindow::new()?;
    // The name of cardbox.desktop: a Wayland desktop finds the icon by it.
    // Only once there is a window, and before it is shown.
    slint::set_xdg_app_id("cardbox")?;
    lang::apply();
    ui.set_italian(lang::is_italian());
    ui.set_host_info(host_info().into());
    ui.set_host_memory(cardbox_vmm::host::memory_mb().unwrap_or(8192) as i32);
    ui.set_host_cpus(cardbox_vmm::host::cpus() as i32);
    let state = Rc::new(RefCell::new(State {
        manager,
        vms: Vec::new(),
        running: HashMap::new(),
        consoles: HashMap::new(),
        shown_console: None,
        draft: None,
        seen: Vec::new(),
        next_check: std::time::Instant::now(),
    }));
    state.borrow_mut().reload(&ui, None);
    status(
        &ui,
        &tr!(
            "Cartella macchine: {}",
            "Folder of the machines: {}",
            state.borrow().manager.home().display()
        ),
        false,
    );
    if let Err(e) = vm_path() {
        status(&ui, &tr!("Attenzione: {e}", "Warning: {e}"), true);
    }

    let weak = ui.as_weak();
    macro_rules! handler {
        ($setter:ident, |$st:ident, $ui:ident $(, $arg:ident : $ty:ty)*| $body:block) => {{
            let state = state.clone();
            let weak = weak.clone();
            ui.$setter(move |$($arg: $ty),*| {
                let Some($ui) = weak.upgrade() else { return };
                let mut guard = state.borrow_mut();
                let $st = &mut *guard;
                $body
            });
        }};
    }

    handler!(on_vm_selected, |st, ui, _i: i32| {
        st.on_selected(&ui);
    });

    handler!(on_create_vm, |st,
                            ui,
                            name: SharedString,
                            memory: i32,
                            cpus: i32,
                            disk_mb: i32,
                            demo: bool| {
        let r = create_vm(&st.manager, &name, memory, cpus, disk_mb, demo);
        if r.is_ok() {
            ui.set_show_new(false);
            st.reload(&ui, Some(name.trim()));
        }
        report(&ui, r);
    });

    handler!(on_choose_language, |st, ui, italian: bool| {
        let r = lang::choose(st.manager.home(), italian);
        ui.set_italian(lang::is_italian());
        ui.set_host_info(host_info().into());
        st.reload(&ui, None);
        report(
            &ui,
            r.map(|()| ts!("Lingua: italiano.", "Language: English.").to_string())
                .map_err(Into::into),
        );
    });

    handler!(on_start_vm, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.start(&cfg)?;
            Ok(cfg.name)
        });
        if let Ok(name) = &r {
            st.reload(&ui, Some(name));
        }
        report(&ui, r.map(|n| tr!("'{n}' avviata.", "'{n}' started.")));
    });

    handler!(on_stop_vm, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.stop(&cfg.name)?;
            Ok(tr!(
                "Spegnimento di '{}'...",
                "Powering '{}' off...",
                cfg.name
            ))
        });
        report(&ui, r);
    });

    handler!(on_discard_state, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.manager.discard_saved_state(&cfg.name)?;
            Ok(tr!(
                "Stato salvato di '{}' scartato: al prossimo avvio parte da zero.",
                "Saved state of '{}' discarded: the next start is from scratch.",
                cfg.name
            ))
        });
        st.reload(&ui, None);
        report(&ui, r);
    });

    handler!(on_delete_vm, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.manager.delete(&cfg.name)?;
            st.consoles.remove(&cfg.name);
            Ok(tr!("'{}' eliminata.", "'{}' deleted.", cfg.name))
        });
        ui.set_show_delete(false);
        st.reload(&ui, None);
        report(&ui, r);
    });

    handler!(on_clone_vm, |st, ui, i: i32, name: SharedString| {
        let r = st.selected_index(i).and_then(|cfg| {
            let c = st.manager.clone_vm(&cfg.name, name.trim())?;
            Ok(c.name)
        });
        if let Ok(n) = &r {
            ui.set_show_clone(false);
            st.reload(&ui, Some(n));
        }
        report(
            &ui,
            r.map(|n| tr!("Clone '{n}' creato.", "Clone '{n}' created.")),
        );
    });

    // ---- settings page ---------------------------------------------------
    macro_rules! settings_handler {
        ($setter:ident, |$st:ident, $ui:ident $(, $arg:ident : $ty:ty)*| $body:block) => {{
            let state = state.clone();
            let weak = weak.clone();
            ui.global::<Settings>().$setter(move |$($arg: $ty),*| {
                let Some($ui) = weak.upgrade() else { return };
                let mut guard = state.borrow_mut();
                let $st = &mut *guard;
                $body
            });
        }};
    }
    /// Runs an edit on the draft, then refreshes the lists.
    macro_rules! edit {
        ($st:ident, $ui:ident, |$d:ident| $body:expr) => {{
            let r: Result<()> = match $st.draft.as_mut() {
                Some($d) => $body,
                None => Ok(()),
            };
            match r {
                Ok(()) => {
                    if let Some(d) = &$st.draft {
                        settings::refresh(&$ui, &$st.manager, d);
                    }
                    settings::mark_dirty(&$ui);
                }
                Err(e) => report(&$ui, Err(e)),
            }
        }};
    }

    settings_handler!(on_changed, |_st, ui| {
        settings::mark_dirty(&ui);
    });
    settings_handler!(on_boot_move, |st, ui, i: i32, delta: i32| {
        edit!(st, ui, |d| {
            settings::boot_move(d, i as usize, delta);
            Ok(())
        });
    });
    settings_handler!(on_boot_toggle, |st, ui, i: i32, on: bool| {
        edit!(st, ui, |d| {
            settings::boot_toggle(d, i as usize, on);
            Ok(())
        });
    });
    settings_handler!(on_storage_choose, |st, ui, slot: i32| {
        let manager = &st.manager;
        let mut picked = false;
        edit!(st, ui, |d| settings::storage_choose(d, manager, slot as u8)
            .map(|p| picked = p));
        let _ = picked;
    });
    settings_handler!(on_storage_new, |st, ui, slot: i32, size_mb: i32| {
        let manager = &st.manager;
        let mut created = String::new();
        edit!(st, ui, |d| settings::storage_new(
            d,
            manager,
            slot as u8,
            size_mb.max(1) as u64
        )
        .map(|f| created = f));
        if !created.is_empty() {
            status(
                &ui,
                &tr!(
                    "Disco {created} creato: premi «Salva» per collegarlo.",
                    "Disk {created} created: press “Save” to attach it."
                ),
                false,
            );
        }
    });
    settings_handler!(on_folder_add, |st, ui| {
        edit!(st, ui, |d| settings::folder_add(d).map(|_| ()));
    });
    settings_handler!(on_folder_remove, |st, ui, i: i32| {
        edit!(st, ui, |d| {
            if (i as usize) < d.cfg.shared_folders.len() {
                d.cfg.shared_folders.remove(i as usize);
            }
            Ok(())
        });
    });
    // The list stays as it is: the field being edited is in it.
    settings_handler!(
        on_folder_name,
        |st, ui, i: i32, name: slint::SharedString| {
            let draft = st.draft.as_mut();
            if let Some(f) = draft.and_then(|d| d.cfg.shared_folders.get_mut(i as usize)) {
                f.name = name.into();
                settings::mark_dirty(&ui);
            }
        }
    );
    settings_handler!(on_folder_read_only, |st, ui, i: i32, on: bool| {
        edit!(st, ui, |d| {
            if let Some(f) = d.cfg.shared_folders.get_mut(i as usize) {
                f.read_only = on;
            }
            Ok(())
        });
    });
    settings_handler!(on_storage_remove, |st, ui, slot: i32| {
        edit!(st, ui, |d| {
            settings::storage_remove(d, slot as u8);
            Ok(())
        });
    });
    settings_handler!(on_net_enabled, |st, ui, i: i32, on: bool| {
        edit!(st, ui, |d| {
            if let Some(n) = d.cfg.network.get_mut(i as usize) {
                n.enabled = on;
            }
            Ok(())
        });
    });
    settings_handler!(on_net_attachment, |st, ui, i: i32, a: i32| {
        edit!(st, ui, |d| {
            if let Some(n) = d.cfg.network.get_mut(i as usize) {
                n.attachment = match a {
                    1 => NetAttachment::None,
                    2 => NetAttachment::Internal,
                    3 => NetAttachment::NatNetwork,
                    4 => NetAttachment::HostOnly,
                    5 => NetAttachment::Bridged,
                    _ => NetAttachment::Nat,
                };
            }
            Ok(())
        });
    });
    settings_handler!(on_net_mac, |st, ui, i: i32, mac: SharedString| {
        // Typed text: no refresh, which would move the cursor.
        if let Some(n) = st
            .draft
            .as_mut()
            .and_then(|d| d.cfg.network.get_mut(i as usize))
        {
            n.mac = mac.to_string();
        }
        settings::mark_dirty(&ui);
    });
    settings_handler!(on_net_model, |st, ui, i: i32, m: i32| {
        edit!(st, ui, |d| {
            if let Some(n) = d.cfg.network.get_mut(i as usize) {
                n.model = if m == 1 {
                    NicModel::Virtio
                } else {
                    NicModel::E1000
                };
            }
            Ok(())
        });
    });
    settings_handler!(on_net_intnet, |st, ui, i: i32, name: SharedString| {
        if let Some(n) = st
            .draft
            .as_mut()
            .and_then(|d| d.cfg.network.get_mut(i as usize))
        {
            n.internal_network = name.trim().to_string();
        }
        settings::mark_dirty(&ui);
    });
    settings_handler!(on_net_new_mac, |st, ui, i: i32| {
        edit!(st, ui, |d| {
            if let Some(n) = d.cfg.network.get_mut(i as usize) {
                n.mac = cardbox_core::config::random_mac();
            }
            Ok(())
        });
    });
    settings_handler!(
        on_net_add_forward,
        |st, ui, i: i32, proto: i32, host: i32, guest: i32| {
            edit!(st, ui, |d| settings::net_forward(
                d, i as usize, proto, host, guest
            ));
        }
    );
    settings_handler!(on_net_remove_forward, |st, ui, i: i32, k: i32| {
        edit!(st, ui, |d| {
            if let Some(n) = d.cfg.network.get_mut(i as usize) {
                if (k as usize) < n.port_forwards.len() {
                    n.port_forwards.remove(k as usize);
                }
            }
            Ok(())
        });
    });
    settings_handler!(on_save, |st, ui| {
        let r = (|| {
            let d = st
                .draft
                .as_ref()
                .context(ts!("nessuna macchina selezionata", "no machine selected"))?;
            if st.is_running(&d.cfg.name) {
                bail!(tr!(
                    "spegni la macchina prima di modificarla",
                    "power the machine off before changing it"
                ));
            }
            let cfg = settings::collect(&ui, d)?;
            st.manager.save(&cfg)?;
            if let Some(d) = st.draft.as_mut() {
                d.commit(&st.manager, &cfg);
            }
            Ok(cfg.name)
        })();
        if let Ok(name) = &r {
            st.reload(&ui, Some(name));
        }
        report(
            &ui,
            r.map(|n| tr!("Impostazioni di '{n}' salvate.", "Settings of '{n}' saved.")),
        );
    });
    settings_handler!(on_revert, |st, ui| {
        st.on_selected(&ui);
        status(&ui, ts!("Modifiche annullate.", "Changes undone."), false);
    });

    handler!(on_take_snapshot, |st, ui, i: i32, name: SharedString| {
        let r = st.selected_index(i).and_then(|cfg| {
            let s = st.manager.take_snapshot(&cfg.name, name.trim(), "")?;
            Ok(tr!("Snapshot '{}' creato.", "Snapshot '{}' taken.", s.name))
        });
        st.reload(&ui, None);
        report(&ui, r);
    });

    handler!(on_restore_snapshot, |st, ui, i: i32, snap: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            let s = cfg
                .snapshots
                .get(snap as usize)
                .context(ts!("snapshot non valido", "not a valid snapshot"))?;
            st.manager.restore_snapshot(&cfg.name, &s.id.to_string())?;
            Ok(tr!(
                "Snapshot '{}' ripristinato.",
                "Snapshot '{}' restored.",
                s.name
            ))
        });
        st.reload(&ui, None);
        st.on_selected(&ui);
        report(&ui, r);
    });

    handler!(on_delete_snapshot, |st, ui, i: i32, snap: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            let s = cfg
                .snapshots
                .get(snap as usize)
                .context(ts!("snapshot non valido", "not a valid snapshot"))?;
            st.manager.delete_snapshot(&cfg.name, &s.id.to_string())?;
            Ok(tr!(
                "Snapshot '{}' eliminato.",
                "Snapshot '{}' deleted.",
                s.name
            ))
        });
        st.reload(&ui, None);
        report(&ui, r);
    });

    handler!(on_send_input, |st, ui, i: i32, text: SharedString| {
        let r = st.selected_index(i).and_then(|cfg| {
            let vm = st.running.get_mut(&cfg.name).context(ts!(
                "la macchina non è in esecuzione",
                "the machine is not running"
            ))?;
            let stdin = vm
                .stdin
                .as_mut()
                .context(ts!("input non disponibile", "input not available"))?;
            stdin.write_all(text.as_bytes())?;
            stdin.flush()?;
            Ok(())
        });
        if let Err(e) = r {
            report(&ui, Err(e));
        }
    });

    // Brings the window of a running machine to the front: the request is a
    // file in the machine's folder, so any window answers, whoever opened it.
    handler!(on_show_vm, |st, ui, i: i32| {
        let Ok(cfg) = st.selected_index(i) else {
            return;
        };
        let request = st.manager.show_request_path(&cfg.name);
        if let Err(e) = std::fs::write(&request, b"") {
            status(
                &ui,
                &tr!(
                    "Impossibile mostrare la finestra: {e}",
                    "Cannot show the window: {e}"
                ),
                true,
            );
            return;
        }
        let weak = ui.as_weak();
        let (name, home) = (cfg.name.clone(), st.manager.home().to_path_buf());
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (name, home) = st.manager.arm_place(&name).unwrap_or((name, home));
        slint::Timer::single_shot(Duration::from_millis(800), move || {
            // Not taken: no window shows this machine (started from the
            // command line, without one), so open one connected to it.
            if std::fs::remove_file(&request).is_err() {
                return;
            }
            let opened = vm_path().and_then(|exe| {
                let mut cmd = Command::new(exe);
                cmd.arg("--home").arg(&home).arg("--attach").arg(&name);
                cmd.stdin(Stdio::null()).stdout(Stdio::null());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }
                let mut child = cmd.spawn()?;
                std::thread::spawn(move || child.wait());
                Ok(())
            });
            if let (Err(e), Some(ui)) = (opened, weak.upgrade()) {
                status(
                    &ui,
                    &tr!(
                        "Impossibile mostrare '{name}': {e:#}",
                        "Cannot show '{name}': {e:#}"
                    ),
                    true,
                );
            }
        });
    });

    handler!(on_open_folder, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            let dir = st.manager.vm_dir(&cfg.name);
            let opener = if cfg!(windows) {
                "explorer"
            } else if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            Command::new(opener).arg(&dir).spawn()?;
            Ok(tr!("Aperta {}", "Opened {}", dir.display()))
        });
        report(&ui, r);
    });

    {
        let (home, state) = (state.borrow().manager.home().to_path_buf(), state.clone());
        update::init(&ui, home, move || state.borrow().any_running());
    }

    // Poll child processes and console buffers.
    let timer = Timer::default();
    {
        let state = state.clone();
        let weak = weak.clone();
        timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut st = state.borrow_mut();
            let ended = st.reap();
            let mut backend_changed = false;
            if let Some(name) = st.shown_console.clone() {
                let console = st.console(&name);
                let mut c = console.lock().unwrap();
                if c.dirty {
                    c.dirty = false;
                    backend_changed = !c.backend.is_empty();
                    ui.set_console_text(c.text.as_str().into());
                }
                ui.set_console_running(st.running.contains_key(&name));
            }
            if !ended.is_empty() || backend_changed {
                st.reload(&ui, None);
                // The machine may have changed its disks (live snapshots).
                if !ended.is_empty() && !ui.global::<Settings>().get_dirty() {
                    st.on_selected(&ui);
                }
            }
            if let Some(msg) = ended.last() {
                status(&ui, msg, false);
            }
            if !ui.global::<Settings>().get_dirty() {
                st.check_outside(&ui);
            }
        });
    }

    ui.run()?;

    // Closing the manager powers off the machines it started.
    for (_, mut vm) in state.borrow_mut().running.drain() {
        let _ = vm.child.kill();
        let _ = vm.child.wait();
    }
    Ok(())
}
