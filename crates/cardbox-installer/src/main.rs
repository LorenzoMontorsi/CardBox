//! Graphical installer for CardBox. With no arguments it shows a window;
//! `--silent` (or `/S`) installs to the default folder without one, and
//! `--uninstall` removes a previous install. `--update FOLDER`, from the
//! manager, waits for it to close, installs there and opens it again. The exit
//! code is 0 on success.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "linux.rs")]
mod system;

use slint::{ComponentHandle, Model, VecModel};
use std::path::PathBuf;
use std::rc::Rc;

slint::include_modules!();

// The CardBox binaries, baked in by build.rs: (name, bytes).
include!(concat!(env!("OUT_DIR"), "/payload.rs"));

/// One installation step.
pub struct Task {
    pub title: &'static str,
    pub detail: &'static str,
    pub run: Box<dyn FnOnce() -> Result<(), String> + Send>,
}

fn quiet(dir: PathBuf) -> i32 {
    let mut code = 0;
    for t in system::tasks(dir, PAYLOAD) {
        if let Err(e) = (t.run)() {
            eprintln!("{}: {e}", t.title);
            code = 1;
        }
    }
    code
}

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--uninstall") {
        std::process::exit(system::uninstall());
    }
    if args.iter().any(|a| a == "/S" || a == "--silent") {
        std::process::exit(quiet(system::default_dir()));
    }

    let update = args
        .iter()
        .position(|a| a == "--update")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let ui = InstallerWindow::new()?;
    let dir = update.clone().unwrap_or_else(system::default_dir);
    ui.set_install_path(dir.to_string_lossy().to_string().into());

    let weak = ui.as_weak();
    ui.on_browse(move || {
        if let (Some(ui), Some(dir)) = (weak.upgrade(), system::browse()) {
            ui.set_install_path(dir.into());
        }
    });

    let updating = update.is_some();
    let weak = ui.as_weak();
    let started = std::cell::Cell::new(false);
    ui.on_install(move || {
        let Some(ui) = weak.upgrade() else { return };
        if started.replace(true) {
            return;
        }
        let dir = PathBuf::from(ui.get_install_path().to_string());
        let tasks = system::tasks(dir, PAYLOAD);
        let steps: Vec<Step> = tasks
            .iter()
            .map(|t| Step {
                title: t.title.into(),
                detail: t.detail.into(),
                state: 0,
            })
            .collect();
        ui.set_steps(Rc::new(VecModel::from(steps)).into());
        ui.set_stage(1);
        let weak = weak.clone();
        let update = update.clone();
        std::thread::spawn(move || install(tasks, weak, update));
    });

    ui.on_dismiss(|| {
        slint::quit_event_loop().ok();
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || match weak.upgrade() {
        Some(ui) if ui.get_stage() == 1 => slint::CloseRequestResponse::KeepWindowShown,
        _ => slint::CloseRequestResponse::HideWindow,
    });
    if updating {
        ui.invoke_install();
    }
    ui.run()
}

/// `update`: where the manager was, to be opened again.
fn install(tasks: Vec<Task>, weak: slint::Weak<InstallerWindow>, update: Option<PathBuf>) {
    if let Some(dir) = &update {
        system::wait_closed(dir);
    }
    let show = |i: usize, state: i32, detail: Option<String>| {
        weak.upgrade_in_event_loop(move |ui| {
            let steps = ui.get_steps();
            if let Some(mut s) = steps.row_data(i) {
                s.state = state;
                if let Some(d) = detail {
                    s.detail = d.into();
                }
                steps.set_row_data(i, s);
            }
        })
        .ok();
    };
    let mut failed = false;
    for (i, t) in tasks.into_iter().enumerate() {
        show(i, 1, None);
        match (t.run)() {
            Ok(()) => show(i, 2, None),
            Err(e) => {
                failed = true;
                show(i, 3, Some(e));
            }
        }
    }
    if let (Some(dir), false) = (&update, failed) {
        if system::open(dir).is_ok() {
            slint::quit_event_loop().ok();
            return;
        }
    }
    weak.upgrade_in_event_loop(move |ui| {
        ui.set_stage(if failed { 3 } else { 2 });
        ui.set_message(
            if failed {
                "Qualcosa non è riuscito. Correggi il problema e riprova."
            } else {
                "Installazione completata. Trovi CardBox nel menu Start."
            }
            .into(),
        );
    })
    .ok();
}
