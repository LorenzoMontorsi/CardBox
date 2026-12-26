//! Setup of the Guest Additions. It runs inside the guest, from their CD.
//! `Setup /q` installs without a window; the exit code is 0 if all went well.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "linux.rs")]
mod system;

use slint::{ComponentHandle, Model, VecModel};
use std::path::PathBuf;
use std::rc::Rc;

slint::include_modules!();

/// One thing to install.
struct Task {
    title: &'static str,
    detail: &'static str,
    /// Whether a restart is needed to complete it, or what went wrong.
    run: Box<dyn FnOnce() -> Result<bool, String> + Send>,
}

fn cd() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.parent()?.to_path_buf()))
        .unwrap_or_default()
}

fn quiet() -> i32 {
    let tasks = match system::tasks(&cd()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut code = 0;
    for t in tasks {
        if let Err(e) = (t.run)() {
            eprintln!("{}: {e}", t.title);
            code = 1;
        }
    }
    code
}

fn main() -> Result<(), slint::PlatformError> {
    if std::env::args()
        .skip(1)
        .any(|a| a == "/q" || a == "--quiet")
    {
        std::process::exit(quiet());
    }
    let ui = SetupWindow::new()?;
    if cfg!(windows) {
        ui.set_notice(
            "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\n\
             https://github.com/winfsp/winfsp"
                .into(),
        );
    }
    let tasks = match system::tasks(&cd()) {
        Ok(tasks) => tasks,
        Err(e) => {
            ui.set_stage(4);
            ui.set_message(e.into());
            Vec::new()
        }
    };
    let steps: Vec<Step> = tasks
        .iter()
        .map(|t| Step {
            title: t.title.into(),
            detail: t.detail.into(),
            state: 0,
        })
        .collect();
    ui.set_steps(Rc::new(VecModel::from(steps)).into());

    let mut tasks = Some(tasks);
    let weak = ui.as_weak();
    ui.on_install(move || {
        let (Some(tasks), Some(ui)) = (tasks.take(), weak.upgrade()) else {
            return;
        };
        ui.set_stage(1);
        let weak = weak.clone();
        std::thread::spawn(move || install(tasks, weak));
    });
    ui.on_close(|| {
        slint::quit_event_loop().ok();
    });
    ui.on_restart_now(|| {
        system::restart();
        slint::quit_event_loop().ok();
    });
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        // Not in the middle of an installation.
        match weak.upgrade() {
            Some(ui) if ui.get_stage() == 1 => slint::CloseRequestResponse::KeepWindowShown,
            _ => slint::CloseRequestResponse::HideWindow,
        }
    });
    ui.run()
}

fn install(tasks: Vec<Task>, weak: slint::Weak<SetupWindow>) {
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
    let (mut failed, mut restart) = (false, false);
    for (i, t) in tasks.into_iter().enumerate() {
        show(i, 1, None);
        match (t.run)() {
            Ok(r) => {
                restart |= r;
                show(i, 2, None);
            }
            Err(e) => {
                failed = true;
                show(i, 3, Some(e));
            }
        }
    }
    weak.upgrade_in_event_loop(move |ui| {
        ui.set_restart(restart);
        ui.set_stage(if failed { 3 } else { 2 });
        ui.set_message(
            match (failed, restart) {
                (true, _) => "Qualcosa non è riuscito. Puoi riavviare il Setup per riprovare.",
                (_, true) => "Installazione completata. Riavvia la macchina per finire.",
                _ => "Installazione completata.",
            }
            .into(),
        );
    })
    .ok();
}
