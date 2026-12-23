//! CardBox Manager: Slint GUI.
//!
//! Each machine runs in its own `cardbox-vm` window process (like
//! VirtualBox's VirtualBoxVM): a crashing VM cannot take the manager down,
//! and hypervisors that allow one VM per process (WHP) can run several.
//! The child's stdout/stderr feed the console tab and its stdin carries
//! keyboard input to the guest's serial port.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{bail, Context, Result};
use cardbox_core::disk::{self, DiskFormat};
use cardbox_core::{Accel, DiskAttachment, Firmware, VmConfig, VmManager};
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

fn accel_index(a: Accel) -> i32 {
    match a {
        Accel::Auto => 0,
        Accel::Hw => 1,
        Accel::Interp => 2,
    }
}

fn accel_from_index(i: i32) -> Accel {
    match i {
        1 => Accel::Hw,
        2 => Accel::Interp,
        _ => Accel::Auto,
    }
}

fn accel_label(a: Accel) -> &'static str {
    match a {
        Accel::Auto => "Automatica (hardware se disponibile)",
        Accel::Hw => "Solo hardware",
        Accel::Interp => "Interprete software",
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
    fn is_running(&self, name: &str) -> bool {
        self.running.contains_key(name) || self.manager.is_running(name)
    }

    fn console(&mut self, name: &str) -> Arc<Mutex<Console>> {
        self.consoles.entry(name.to_string()).or_default().clone()
    }

    fn item(&self, cfg: &VmConfig) -> VmItem {
        let running = self.is_running(&cfg.name);
        let disks = if cfg.disks.is_empty() {
            "nessuno".to_string()
        } else {
            cfg.disks
                .iter()
                .map(|d| {
                    let path = self.manager.resolve_disk(cfg, &d.path);
                    let slot = if d.slot == 0 {
                        "Primario master"
                    } else {
                        "Primario slave"
                    };
                    match disk::open_disk(&path, true) {
                        Ok(img) => format!(
                            "{slot}: {} ({}, {} virtuali, {} usati)",
                            path.file_name().unwrap_or_default().to_string_lossy(),
                            img.format(),
                            human(img.sector_count() * disk::SECTOR_SIZE as u64),
                            human(img.allocated_bytes())
                        ),
                        Err(e) => format!("{slot}: {} (non disponibile: {e})", path.display()),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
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
            state: if running { "In esecuzione" } else { "Spenta" }.into(),
            running,
            memory: cfg.memory_mb as i32,
            cpus: cfg.cpus as i32,
            accel: accel_label(cfg.accel).into(),
            backend: backend.into(),
            disks: disks.into(),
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
            .context("nessuna macchina selezionata")
    }

    /// Reloads the machine list, keeping the selection on the same name.
    fn reload(&mut self, ui: &AppWindow, select: Option<&str>) {
        let keep = select
            .map(str::to_string)
            .or_else(|| self.selected(ui).map(|c| c.name.clone()));
        match self.manager.list() {
            Ok(v) => self.vms = v,
            Err(e) => status(ui, &format!("Impossibile leggere le macchine: {e}"), true),
        }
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
        }
    }

    fn fill_snapshots(&self, ui: &AppWindow) {
        let items: Vec<StandardListViewItem> = self
            .selected(ui)
            .map(|c| {
                c.snapshots
                    .iter()
                    .map(|s| {
                        let text = if s.description.is_empty() {
                            s.name.clone()
                        } else {
                            format!("{} — {}", s.name, s.description)
                        };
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
        ui.set_edit_memory(cfg.memory_mb as i32);
        ui.set_edit_cpus(cfg.cpus as i32);
        ui.set_edit_accel(accel_index(cfg.accel));
        ui.set_edit_os(cfg.os_type.as_str().into());
        ui.set_edit_firmware(match cfg.firmware {
            Firmware::Auto => 0,
            Firmware::Bios => 1,
            Firmware::Direct => 2,
        });
        ui.set_edit_cdrom(
            cfg.cdrom
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
                .into(),
        );
        ui.set_edit_description(cfg.description.as_str().into());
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
            bail!("'{}' è già in esecuzione", cfg.name);
        }
        let mut cmd = Command::new(vm_path()?);
        cmd.arg("--home").arg(self.manager.home()).arg(&cfg.name);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .context("impossibile avviare il processo della VM")?;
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
            Some(vm) => vm.child.kill().context("impossibile spegnere la VM"),
            None if self.manager.is_running(name) => {
                bail!("'{name}' è stata avviata fuori da CardBox Manager: spegnila da lì")
            }
            None => bail!("'{name}' non è in esecuzione"),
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
                    Some(0) => format!("'{name}' si è spenta."),
                    Some(c) => format!("'{name}' si è spenta (codice {c})."),
                    None => format!("'{name}' è stata spenta."),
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
        Err(e) => status(ui, &format!("Errore: {e:#}"), true),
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
        cfg.description = "Settore di boot demo: console seriale + lettura disco ATA".into();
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
    Ok(format!("Macchina '{}' creata.", cfg.name))
}

fn host_info() -> String {
    format!(
        "{}-{} · una VM per processo",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn main() -> Result<()> {
    let manager = VmManager::from_env().context("impossibile aprire la cartella delle macchine")?;
    let ui = AppWindow::new()?;
    ui.set_host_info(host_info().into());
    let state = Rc::new(RefCell::new(State {
        manager,
        vms: Vec::new(),
        running: HashMap::new(),
        consoles: HashMap::new(),
        shown_console: None,
    }));
    state.borrow_mut().reload(&ui, None);
    status(
        &ui,
        &format!(
            "Cartella macchine: {}",
            state.borrow().manager.home().display()
        ),
        false,
    );
    if let Err(e) = vm_path() {
        status(&ui, &format!("Attenzione: {e}"), true);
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

    handler!(on_start_vm, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.start(&cfg)?;
            Ok(cfg.name)
        });
        if let Ok(name) = &r {
            st.reload(&ui, Some(name));
        }
        report(&ui, r.map(|n| format!("'{n}' avviata.")));
    });

    handler!(on_stop_vm, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.stop(&cfg.name)?;
            Ok(format!("Spegnimento di '{}'...", cfg.name))
        });
        report(&ui, r);
    });

    handler!(on_delete_vm, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            st.manager.delete(&cfg.name)?;
            st.consoles.remove(&cfg.name);
            Ok(format!("'{}' eliminata.", cfg.name))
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
        report(&ui, r.map(|n| format!("Clone '{n}' creato.")));
    });

    handler!(on_save_settings, |st, ui, i: i32| {
        let r = st.selected_index(i).and_then(|mut cfg| {
            if st.is_running(&cfg.name) {
                bail!("spegni la macchina prima di modificarla");
            }
            cfg.memory_mb = ui.get_edit_memory().max(1) as u32;
            cfg.cpus = ui.get_edit_cpus().max(1) as u32;
            cfg.accel = accel_from_index(ui.get_edit_accel());
            cfg.os_type = ui.get_edit_os().trim().to_string();
            cfg.firmware = match ui.get_edit_firmware() {
                1 => Firmware::Bios,
                2 => Firmware::Direct,
                _ => Firmware::Auto,
            };
            let iso = ui.get_edit_cdrom().trim().trim_matches('"').to_string();
            cfg.cdrom = if iso.is_empty() {
                None
            } else {
                let path = PathBuf::from(&iso);
                if !path.is_file() {
                    bail!("file ISO non trovato: {iso}");
                }
                Some(path)
            };
            cfg.description = ui.get_edit_description().trim().to_string();
            st.manager.save(&cfg)?;
            Ok(cfg.name)
        });
        st.reload(&ui, None);
        report(&ui, r.map(|n| format!("Impostazioni di '{n}' salvate.")));
    });

    handler!(on_take_snapshot, |st, ui, i: i32, name: SharedString| {
        let r = st.selected_index(i).and_then(|cfg| {
            let s = st.manager.take_snapshot(&cfg.name, name.trim(), "")?;
            Ok(format!("Snapshot '{}' creato.", s.name))
        });
        st.reload(&ui, None);
        report(&ui, r);
    });

    handler!(on_restore_snapshot, |st, ui, i: i32, snap: i32| {
        let r = st.selected_index(i).and_then(|cfg| {
            let s = cfg
                .snapshots
                .get(snap as usize)
                .context("snapshot non valido")?;
            st.manager.restore_snapshot(&cfg.name, &s.id.to_string())?;
            Ok(format!("Snapshot '{}' ripristinato.", s.name))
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
                .context("snapshot non valido")?;
            st.manager.delete_snapshot(&cfg.name, &s.id.to_string())?;
            Ok(format!("Snapshot '{}' eliminato.", s.name))
        });
        st.reload(&ui, None);
        report(&ui, r);
    });

    handler!(on_send_input, |st, ui, i: i32, text: SharedString| {
        let r = st.selected_index(i).and_then(|cfg| {
            let vm = st
                .running
                .get_mut(&cfg.name)
                .context("la macchina non è in esecuzione")?;
            let stdin = vm.stdin.as_mut().context("input non disponibile")?;
            stdin.write_all(text.as_bytes())?;
            stdin.flush()?;
            Ok(())
        });
        if let Err(e) = r {
            report(&ui, Err(e));
        }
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
            Ok(format!("Aperta {}", dir.display()))
        });
        report(&ui, r);
    });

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
            }
            if let Some(msg) = ended.last() {
                status(&ui, msg, false);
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
