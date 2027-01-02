//! The same per-user helper serves the timer and the menu. No network or
//! systemd calls run on the UI thread.
use adw::prelude::*;
use gtk::{gio, glib};
use std::{cell::Cell, process::Command, rc::Rc};

#[derive(serde::Deserialize)]
struct Status {
    installed: String,
    enabled: bool,
}

fn run(action: &str) -> Result<String, String> {
    let unavailable =
        || "Automatic updates require the CachyOS package installed in ~/.local.".to_string();
    let dir = std::env::home_dir()
        .ok_or_else(unavailable)?
        .join(".local/bin");
    // An atomic upgrade can leave the running executable marked "(deleted)".
    let exe = std::env::current_exe().map_err(|_| unavailable())?;
    if exe.parent() != Some(dir.as_path()) {
        return Err(unavailable());
    }
    let result = Command::new(dir.join("voxl-client-update"))
        .arg(action)
        .output()
        .map_err(|_| unavailable())?;
    let text = String::from_utf8_lossy(&result.stdout).trim().to_owned();
    if result.status.success() {
        Ok(text)
    } else {
        Err(if text.is_empty() {
            "Couldn’t run the viewer updater.".into()
        } else {
            text
        })
    }
}

pub(super) fn present(win: &adw::ApplicationWindow) {
    let dialog = adw::AlertDialog::new(Some("Software Updates"), Some("Reading update settings…"));
    dialog.add_response("close", "Close");
    dialog.set_close_response("close");
    let controls = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let apply = gtk::Button::with_label("Update Now");
    apply.add_css_class("suggested-action");
    let toggle = gtk::Button::new();
    controls.append(&apply);
    controls.append(&toggle);
    controls.set_visible(false);
    dialog.set_extra_child(Some(&controls));
    dialog.present(Some(win));

    let enabled = Rc::new(Cell::new(false));
    let refresh = glib::clone!(
        #[strong]
        enabled,
        #[weak]
        dialog,
        #[weak]
        controls,
        #[weak]
        toggle,
        move |action: &'static str| {
            controls.set_sensitive(false);
            dialog.set_body(match action {
                "apply" => "Checking for a signed viewer update…",
                "status" => "Reading update settings…",
                _ => "Updating the schedule…",
            });
            let enabled = enabled.clone();
            let weak = dialog.downgrade();
            let toggle = toggle.clone();
            let controls = controls.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    let message = if action == "status" {
                        String::new()
                    } else {
                        run(action).unwrap_or_else(|e| e)
                    };
                    let status = run("status-json")?;
                    let info = serde_json::from_str::<Status>(&status)
                        .map_err(|_| "Couldn’t read update settings.".to_string())?;
                    Ok::<_, String>((message, info))
                })
                .await;
                let Some(dialog) = weak.upgrade() else { return };
                match result {
                    Ok(Ok((message, info))) => {
                        let running = env!("CARGO_PKG_VERSION");
                        let version = if info.installed == running {
                            format!("Viewer {running}")
                        } else {
                            format!(
                                "Running {running}. Quit and reopen voxl for {}.",
                                info.installed
                            )
                        };
                        let schedule = if info.enabled {
                            "Checks every three hours. Updates take effect the next time you open voxl."
                        } else {
                            "Automatic updates are off."
                        };
                        dialog.set_body(format!("{version}\n{schedule}\n\n{message}").trim_end());
                        toggle.set_label(if info.enabled {
                            "Turn Off Automatic Updates"
                        } else {
                            "Turn On Automatic Updates"
                        });
                        enabled.set(info.enabled);
                        controls.set_visible(true);
                        controls.set_sensitive(true);
                    }
                    Ok(Err(error)) => dialog.set_body(&error),
                    Err(_) => dialog.set_body("Couldn’t read update settings."),
                }
            });
        }
    );
    refresh("status");
    let update = refresh.clone();
    apply.connect_clicked(move |_| update("apply"));
    toggle.connect_clicked(move |_| {
        refresh(if enabled.get() { "disable" } else { "enable" });
    });
}
