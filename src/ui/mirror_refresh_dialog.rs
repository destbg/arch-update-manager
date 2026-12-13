use crate::helpers::mirrors::refresh_mirrors;
use crate::ui::terminal_page::{capture_terminal_output, terminal_frame};
use crate::{log_error, log_info};
use anyhow::Result;
use gio::Cancellable;
use glib::{Propagation, clone, spawn_future_local};
use gtk4::prelude::*;
use gtk4::{Align, Box as GtkBox, Button, Label, Orientation, Spinner, Window};
use nix::fcntl::{OFlag, open};
use nix::pty::{grantpt, posix_openpt, ptsname_r, unlockpt};
use nix::sys::stat::Mode;
use std::os::fd::OwnedFd;
use vte4::prelude::*;
use vte4::{Pty, Terminal};

pub(crate) fn show_mirror_refresh_dialog(
    parent: &Window,
    command: &'static [&'static str],
    on_success: impl FnOnce() + 'static,
) {
    let dialog = Window::builder()
        .title("Refresh mirrors")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(860)
        .default_height(600)
        .build();
    let content = GtkBox::new(Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    dialog.set_child(Some(&content));

    let heading = GtkBox::new(Orientation::Horizontal, 8);
    let spinner = Spinner::new();
    spinner.start();
    heading.append(&spinner);
    let status = Label::new(Some(&format!("Refreshing mirrors with {}...", command[0])));
    status.add_css_class("heading");
    status.set_wrap(true);
    heading.append(&status);
    content.append(&heading);

    let (terminal, frame) = terminal_frame();
    terminal.set_scroll_on_output(false);
    terminal.connect_eof(|term| capture_terminal_output(term, "mirrors"));
    content.append(&frame);
    let button = Button::with_label("Cancel");
    button.set_halign(Align::End);
    button.connect_clicked(clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    content.append(&button);

    let cancel = Cancellable::new();
    let interrupt = cancel.clone();
    terminal.connect_commit(move |_, input, _| {
        if input == "\x03" {
            interrupt.cancel();
        }
    });
    let cancel_on_close = cancel.clone();
    dialog.connect_close_request(move |_| {
        cancel_on_close.cancel();
        return Propagation::Proceed;
    });
    let cancel_on_destroy = cancel.clone();
    dialog.connect_destroy(move |_| cancel_on_destroy.cancel());
    dialog.present();
    terminal.grab_focus();
    spawn_future_local(async move {
        let result = match attach_pty(&terminal) {
            Ok(tty) => refresh_mirrors(command, &cancel, tty).await,
            Err(error) => Err(error),
        };
        spinner.stop();
        spinner.set_visible(false);
        button.set_label("Close");
        terminal.set_input_enabled(false);
        if cancel.is_cancelled() {
            log_info!("Mirror refresh cancelled");
            status.set_label("Mirror refresh cancelled");
            return;
        }
        match result {
            Ok(()) => {
                log_info!("Mirror list refreshed");
                status.set_label("Mirror list refreshed");
                on_success();
            }
            Err(error) => {
                log_error!("Mirror refresh failed. {error:#}");
                status.set_label(&format!("Mirror refresh failed. {error:#}"));
            }
        }
    });
    return;
}

fn attach_pty(terminal: &Terminal) -> Result<OwnedFd> {
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let master = posix_openpt(flags)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let tty = open(ptsname_r(&master)?.as_str(), flags, Mode::empty())?;
    let pty = Pty::foreign_sync(master.into(), Cancellable::NONE)?;
    terminal.set_pty(Some(&pty));
    return Ok(tty);
}
