//! Firmware versions and updates (a section of the "Headset" page).

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;
use mchose_core::FirmwareTarget;
use mchose_core::firmware::Release;

use crate::state::{Change, Controller, Update, UpdateStatus};

fn target_name(t: FirmwareTarget) -> &'static str {
    match t {
        FirmwareTarget::Receiver => "Receptor 2.4 GHz",
        FirmwareTarget::Headset => "Headset",
    }
}

pub fn build(ctl: &Rc<Controller>) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title("Firmware").build();
    let spinner = adw::Spinner::new();
    let check = gtk::Button::builder()
        .label("Verificar atualizações")
        .tooltip_text("Consulta as versões publicadas no servidor da MCHOSE")
        .css_classes(["flat"])
        .build();
    let header = gtk::Box::builder().spacing(6).valign(gtk::Align::Center).build();
    header.append(&spinner);
    header.append(&check);
    group.set_header_suffix(Some(&header));
    let c = ctl.clone();
    check.connect_clicked(move |_| c.check_firmware());

    let rows = [FirmwareTarget::Receiver, FirmwareTarget::Headset].map(|target| {
        let row = adw::ActionRow::builder().title(target_name(target)).build();
        let version = gtk::Label::builder().css_classes(["dim-label", "numeric"]).selectable(true).build();
        let install = gtk::Button::builder()
            .label("Instalar…")
            .valign(gtk::Align::Center)
            .css_classes(["suggested-action"])
            .visible(false)
            .build();
        row.add_suffix(&version);
        row.add_suffix(&install);
        group.add(&row);
        let c = ctl.clone();
        install.connect_clicked(move |b| {
            if let UpdateStatus::Available(release) = c.update_status(target) {
                confirm(&c, b, release);
            }
        });
        (target, row, version, install)
    });

    let refresh = {
        let ctl = ctl.clone();
        move |change: Change| {
            if !matches!(change, Change::Device | Change::Firmware) {
                return;
            }
            let checking = ctl.checking_firmware.get();
            spinner.set_visible(checking);
            check.set_sensitive(!checking);
            let d = ctl.device.borrow();
            for (target, row, version, install) in &rows {
                version.set_label(&d.firmware(*target).map_or("—".into(), |v| v.to_string()));
                let blocker = d.update_blocker(*target);
                let status = ctl.update_status(*target);
                row.set_subtitle(&match &status {
                    UpdateStatus::Unknown => String::new(),
                    UpdateStatus::Unsupported => "Este modelo não recebe atualizações por USB".into(),
                    UpdateStatus::UpToDate => "Atualizado".into(),
                    UpdateStatus::Available(r) => {
                        let news = format!("Versão {} disponível", r.version);
                        blocker.map_or(news.clone(), |why| format!("{news}. {why}"))
                    }
                });
                install.set_visible(matches!(status, UpdateStatus::Available(_)));
                install.set_sensitive(blocker.is_none());
            }
        }
    };
    refresh(Change::Firmware);
    ctl.subscribe(refresh);
    group
}

fn confirm(ctl: &Rc<Controller>, parent: &gtk::Button, release: Release) {
    let Some(installed) = ctl.device.borrow().firmware(release.target) else { return };
    let dialog = adw::AlertDialog::builder()
        .heading("Atualizar o firmware?")
        .body(format!(
            "{}: {installed} → {}\n\n\
             A gravação leva alguns minutos. Até o fim, não tire o receptor da porta USB e mantenha o headset ligado \
             e por perto. Se for interrompida, o dispositivo pode parar de funcionar.",
            target_name(release.target),
            release.version
        ))
        .default_response("cancel")
        .close_response("cancel")
        .build();
    dialog.add_responses(&[("cancel", "Cancelar"), ("install", "Atualizar")]);
    dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
    let c = ctl.clone();
    let p = parent.clone();
    dialog.connect_response(Some("install"), move |_, _| run(&c, &p, &release));
    dialog.present(Some(parent));
}

/// Starts the update and follows it in a dialog that only closes when it is over.
fn run(ctl: &Rc<Controller>, parent: &gtk::Button, release: &Release) {
    let target = release.target;
    let bar = gtk::ProgressBar::builder().show_text(true).build();
    let dialog = adw::AlertDialog::builder()
        .heading("Atualizando o firmware")
        .extra_child(&bar)
        .can_close(false)
        .close_response("close")
        .build();

    // Keep the computer awake meanwhile.
    let app = gio::Application::default().and_downcast::<gtk::Application>();
    let window = parent.root().and_downcast::<gtk::Window>();
    let flags = gtk::ApplicationInhibitFlags::SUSPEND | gtk::ApplicationInhibitFlags::LOGOUT;
    let inhibitor = app.map(|a| (a.inhibit(window.as_ref(), flags, Some("Atualizando o firmware do headset")), a));
    let inhibitor = RefCell::new(inhibitor);

    let weak_dialog = dialog.downgrade();
    let weak_ctl = Rc::downgrade(ctl);
    ctl.subscribe(move |change| {
        let (Change::Firmware, Some(dialog), Some(ctl)) = (change, weak_dialog.upgrade(), weak_ctl.upgrade()) else {
            return;
        };
        match &*ctl.update.borrow() {
            Update::Idle => {}
            Update::Downloading => {
                dialog.set_body("Baixando do servidor da MCHOSE…");
                bar.set_text(Some(""));
                bar.pulse();
            }
            Update::Installing(percent) => {
                dialog.set_body("Gravando. Não desconecte o receptor nem desligue o headset.");
                bar.set_text(None);
                bar.set_fraction(f64::from(*percent) / 100.0);
            }
            Update::Finished(result) => {
                if let Some((cookie, app)) = inhibitor.take() {
                    app.uninhibit(cookie);
                }
                let (heading, body) = match (result, target) {
                    (Ok(()), FirmwareTarget::Headset) => (
                        "Firmware atualizado",
                        "Aguarde cerca de 30 segundos e ligue o headset pelo botão.".to_string(),
                    ),
                    (Ok(()), FirmwareTarget::Receiver) => {
                        ("Firmware atualizado", "O receptor reinicia sozinho em cerca de 30 segundos.".to_string())
                    }
                    (Err(e), _) => (
                        "O firmware não foi atualizado",
                        format!("Motivo: {e}.\n\nDesconecte e reconecte o receptor antes de tentar de novo."),
                    ),
                };
                dialog.set_heading(Some(heading));
                dialog.set_body(&body);
                bar.set_visible(false);
                dialog.set_can_close(true);
                if !dialog.has_response("close") {
                    dialog.add_response("close", "Fechar");
                }
            }
        }
    });
    dialog.present(Some(parent));
    ctl.install_firmware(release.clone());
}
