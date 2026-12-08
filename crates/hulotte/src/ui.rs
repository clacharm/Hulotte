//! The window, and how backend events change it.
//!
//! Every string a peer sent (device names, models, file names) is shown as
//! plain text: rows have `use-markup` off, and the dialog body is not markup.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use hulotte_core::{
    Command, Event, Handle, IncomingRequest, Peer, PeerId, RadioState, Transport, format_size,
};

use crate::settings::{Settings, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TransferKey {
    Send(u64),
    Receive(u64),
}

struct TransferRow {
    row: adw::ActionRow,
    bar: gtk::ProgressBar,
}

#[derive(Default)]
struct State {
    peers: HashMap<PeerId, (Peer, adw::ActionRow)>,
    transfers: HashMap<TransferKey, TransferRow>,
    /// Offers not answered yet, with their dialog if one is up.
    incoming: HashMap<u64, (IncomingRequest, Option<adw::AlertDialog>)>,
    /// Offers that were accepted, for the names in their rows.
    accepted: HashMap<u64, IncomingRequest>,
    /// Files given on the command line or by Nautilus, waiting for a device.
    pending_files: Vec<PathBuf>,
    next_transfer: u64,
    /// Each transport's state, and why.
    radios: HashMap<Transport, (RadioState, String)>,
}

pub struct Ui {
    app: adw::Application,
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    banner: adw::Banner,
    visible_row: adw::SwitchRow,
    peers_group: adw::PreferencesGroup,
    no_peers_row: adw::ActionRow,
    transfers_group: adw::PreferencesGroup,
    title: adw::WindowTitle,
    backend: RefCell<Handle>,
    /// Bumped when the backends restart: events of the old ones are ignored.
    generation: Cell<u64>,
    settings: RefCell<Settings>,
    /// Set while the code, not the user, moves the switch.
    syncing_switch: Cell<bool>,
    state: RefCell<State>,
}

impl Ui {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let settings = Settings::load();
        // Apply theme early, before window creation
        settings.apply_theme();
        let backend = settings
            .start_backends()
            .expect("start the backend threads");

        let title = adw::WindowTitle::new("Hulotte", "");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let menu = gio::Menu::new();
        menu.append(Some("Préférences"), Some("app.preferences"));
        menu.append(Some("Diagnostic"), Some("app.diagnostic"));
        menu.append(Some("À propos de Hulotte"), Some("app.about"));
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Menu principal")
            .primary(true)
            .build();
        header.pack_end(&menu_button);

        let banner = adw::Banner::builder().button_label("Annuler").build();

        let visible_row = adw::SwitchRow::builder()
            .title("Visible des appareils à proximité")
            .subtitle("Désactivé")
            .build();
        let radio_group = adw::PreferencesGroup::builder()
            .description(
                "LocalSend : ouvrez l’appli LocalSend sur l’autre appareil, sur le même réseau. \
                 AirDrop : réglez l’iPhone ou le Mac sur « Tout le monde pendant 10 minutes ».",
            )
            .build();
        radio_group.add(&visible_row);

        let no_peers_row = adw::ActionRow::builder()
            .title("Aucun appareil à proximité")
            .subtitle("Activez la visibilité, puis ouvrez LocalSend ou le menu Partager sur l’autre appareil")
            .build();
        no_peers_row.add_css_class("dim-label");
        let peers_group = adw::PreferencesGroup::builder()
            .title("Appareils à proximité")
            .build();
        peers_group.add(&no_peers_row);

        let transfers_group = adw::PreferencesGroup::builder()
            .title("Transferts")
            .visible(false)
            .build();

        let page = adw::PreferencesPage::new();
        page.add(&radio_group);
        page.add(&peers_group);
        page.add(&transfers_group);

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&page));

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&toasts));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Hulotte")
            .default_width(480)
            .default_height(640)
            .content(&view)
            .build();

        let ui = Rc::new(Ui {
            app: app.clone(),
            window,
            toasts,
            banner,
            visible_row,
            peers_group,
            no_peers_row,
            transfers_group,
            title,
            backend: RefCell::new(backend),
            generation: Cell::new(0),
            settings: RefCell::new(settings),
            syncing_switch: Cell::new(false),
            state: RefCell::default(),
        });
        ui.connect_signals();
        ui.update_title();
        ui.listen();
        ui
    }

    pub fn present(&self) {
        self.window.present();
    }

    /// Files to send, from the command line or Nautilus: they wait for the
    /// user to pick a device. AirDrop comes on so devices show up.
    pub fn offer_files(&self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        let count = files.len();
        self.state.borrow_mut().pending_files = files;
        self.banner.set_title(&format!(
            "{} prêt{} à envoyer : choisissez un appareil",
            plural(count, "fichier", "fichiers"),
            if count > 1 { "s" } else { "" }
        ));
        self.banner.set_revealed(true);
        self.visible_row.set_active(true);
    }

    fn connect_signals(self: &Rc<Self>) {
        let ui = Rc::downgrade(self);
        self.visible_row.connect_active_notify(move |row| {
            let Some(ui) = ui.upgrade() else { return };
            if !ui.syncing_switch.get() {
                ui.command(Command::SetVisible(row.is_active()));
            }
        });

        let ui = Rc::downgrade(self);
        self.banner.connect_button_clicked(move |banner| {
            if let Some(ui) = ui.upgrade() {
                ui.state.borrow_mut().pending_files.clear();
            }
            banner.set_revealed(false);
        });

        // Notification buttons: app.answer((id, accept)).
        let answer = gio::SimpleAction::new("answer", Some(&<(u64, bool)>::static_variant_type()));
        let ui = Rc::downgrade(self);
        answer.connect_activate(move |_, parameter| {
            let (Some(ui), Some((id, accept))) =
                (ui.upgrade(), parameter.and_then(|p| p.get::<(u64, bool)>()))
            else {
                return;
            };
            ui.answer(id, accept);
        });
        self.app.add_action(&answer);

        let preferences = gio::SimpleAction::new("preferences", None);
        let ui = Rc::downgrade(self);
        preferences.connect_activate(move |_, _| {
            if let Some(ui) = ui.upgrade() {
                ui.show_preferences();
            }
        });
        self.app.add_action(&preferences);
        self.app
            .set_accels_for_action("app.preferences", &["<Control>comma"]);

        let diagnostic = gio::SimpleAction::new("diagnostic", None);
        let ui = Rc::downgrade(self);
        diagnostic.connect_activate(move |_, _| {
            if let Some(ui) = ui.upgrade() {
                ui.show_diagnostic();
            }
        });
        self.app.add_action(&diagnostic);

        let about = gio::SimpleAction::new("about", None);
        let window = self.window.clone();
        about.connect_activate(move |_, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("Hulotte")
                .application_icon(crate::APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Échanger des fichiers avec un iPhone, un Mac ou tout appareil LocalSend, depuis GNOME.")
                .website("https://github.com/clacharm/Hulotte")
                .issue_url("https://github.com/clacharm/Hulotte/issues")
                .license_type(gtk::License::MitX11)
                .build();
            dialog.add_credit_section(
                Some("Construit sur"),
                &[
                    "owly https://github.com/t4t5/owly",
                    "LocalSend https://github.com/localsend/localsend",
                ],
            );
            dialog.present(Some(&window));
        });
        self.app.add_action(&about);

        let ui = Rc::downgrade(self);
        self.window.connect_close_request(move |_| {
            if let Some(ui) = ui.upgrade() {
                let _ = ui.backend.borrow().send(Command::Shutdown);
            }
            glib::Propagation::Proceed
        });
    }

    /// Feeds backend events into the window, on the GTK main loop.
    fn listen(self: &Rc<Self>) {
        let ui = Rc::downgrade(self);
        let events = self.backend.borrow().events.clone();
        let generation = self.generation.get();
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(ui) = ui.upgrade() else { break };
                if ui.generation.get() != generation {
                    continue; // The last words of backends that were replaced.
                }
                ui.handle(event);
            }
        });
    }

    fn command(&self, command: Command) {
        let result = self.backend.borrow().send(command);
        if let Err(err) = result {
            self.toast(&err.to_string());
        }
    }

    fn toast(&self, text: &str) {
        let toast = adw::Toast::new(text);
        toast.set_use_markup(false);
        self.toasts.add_toast(toast);
    }

    fn handle(self: &Rc<Self>, event: Event) {
        match event {
            Event::Radio {
                transport,
                state,
                reason,
            } => self.radio_changed(transport, state, &reason),
            Event::Message { from, text } => self.message(&from, &text),
            Event::PeerFound(peer) => self.peer_found(peer),
            Event::PeerLost(id) => self.peer_lost(&id),
            Event::Incoming(request) => self.incoming(request),
            Event::IncomingWithdrawn { id } => self.withdrawn(id),
            Event::ReceiveProgress {
                id,
                received,
                total,
            } => self.progress(TransferKey::Receive(id), received, total, "reçus"),
            Event::Received { id, paths } => self.received(id, paths),
            Event::ReceivedUrls { id, urls } => self.received_urls(id, urls),
            Event::ReceiveFailed { id, reason } => self.failed(TransferKey::Receive(id), &reason),
            Event::SendAccepted { transfer } => {
                self.set_status(TransferKey::Send(transfer), "Accepté, envoi en cours…")
            }
            Event::SendProgress {
                transfer,
                sent,
                total,
            } => self.progress(TransferKey::Send(transfer), sent, total, "envoyés"),
            Event::SendDone { transfer } => self.send_done(transfer),
            Event::SendFailed { transfer, reason } => {
                self.failed(TransferKey::Send(transfer), &reason)
            }
            Event::Error(message) => self.toast(&message),
        }
    }

    fn radio_changed(&self, transport: Transport, state: RadioState, reason: &str) {
        let was_active = self.visible_row.is_active();
        let subtitle = {
            let mut st = self.state.borrow_mut();
            st.radios.insert(transport, (state, reason.to_string()));
            let mut parts: Vec<(Transport, RadioState)> =
                st.radios.iter().map(|(t, (s, _))| (*t, *s)).collect();
            parts.sort_by_key(|(t, _)| t.label());
            parts
                .iter()
                .map(|(t, s)| {
                    let what = match s {
                        RadioState::Idle => "désactivé",
                        RadioState::Starting => "démarrage…",
                        RadioState::Up => "visible",
                        RadioState::Stopping => "arrêt…",
                    };
                    format!("{} : {what}", t.label())
                })
                .collect::<Vec<_>>()
                .join(" · ")
        };
        self.visible_row.set_subtitle(&subtitle);

        // A transport stopped while the user wants to be visible: say why.
        if state == RadioState::Idle && was_active {
            let toast = adw::Toast::builder()
                .title(format!("{} s’est arrêté : {reason}", transport.label()))
                .button_label("Diagnostic")
                .action_name("app.diagnostic")
                .timeout(10)
                .build();
            toast.set_use_markup(false);
            self.toasts.add_toast(toast);
        }
        let any_on = self
            .state
            .borrow()
            .radios
            .values()
            .any(|(s, _)| matches!(s, RadioState::Starting | RadioState::Up));
        if was_active && !any_on && state == RadioState::Idle {
            self.set_switch(false);
        }
    }

    /// Moves the switch without telling the backends.
    fn set_switch(&self, on: bool) {
        self.syncing_switch.set(true);
        self.visible_row.set_active(on);
        self.syncing_switch.set(false);
    }

    fn update_title(&self) {
        let settings = self.settings.borrow();
        let subtitle = settings.transports();
        self.title.set_subtitle(&subtitle);
        self.visible_row.set_sensitive(settings.any_transport());
    }

    /// A LocalSend text message: show it, with a way to copy it.
    fn message(&self, from: &str, text: &str) {
        let heading = format!("Message de {from}");
        let dialog = adw::AlertDialog::new(Some(&heading), Some(text));
        dialog.set_heading_use_markup(false);
        dialog.set_body_use_markup(false);
        dialog.add_responses(&[("close", "Fermer"), ("copy", "Copier")]);
        dialog.set_response_appearance("copy", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("copy"));
        dialog.set_close_response("close");
        let text = text.to_string();
        let window = self.window.clone();
        dialog.connect_response(Some("copy"), move |_, _| {
            window.clipboard().set_text(&text);
        });
        dialog.present(Some(&self.window));
        if !self.window.is_active() {
            let notification = gio::Notification::new(&heading);
            notification.set_body(Some(&dialog.body()));
            self.app.send_notification(None, &notification);
        }
    }

    /// Stops the backends and starts them again from the settings.
    fn restart_backends(self: &Rc<Self>) {
        let _ = self.backend.borrow().send(Command::Shutdown);
        self.generation.set(self.generation.get() + 1);
        let was_on = self.visible_row.is_active();

        // Forget what the old backends said.
        let (peers, dialogs) = {
            let mut st = self.state.borrow_mut();
            st.radios.clear();
            let peers: Vec<adw::ActionRow> = st.peers.drain().map(|(_, (_, row))| row).collect();
            let dialogs: Vec<adw::AlertDialog> = st
                .incoming
                .drain()
                .filter_map(|(_, (_, dialog))| dialog)
                .collect();
            (peers, dialogs)
        };
        for row in peers {
            self.peers_group.remove(&row);
        }
        for dialog in dialogs {
            dialog.force_close();
        }
        self.no_peers_row.set_visible(true);
        self.visible_row.set_subtitle("Désactivé");

        let started = self.settings.borrow().start_backends();
        match started {
            Ok(handle) => *self.backend.borrow_mut() = handle,
            Err(err) => self.toast(&format!("Impossible de démarrer : {err}")),
        }
        self.listen();
        self.update_title();
        let any = self.settings.borrow().any_transport();
        self.set_switch(was_on && any);
        if was_on && any {
            self.command(Command::SetVisible(true));
        }
    }

    fn show_diagnostic(self: &Rc<Self>) {
        let ui = Rc::downgrade(self);
        crate::diagnostic_ui::present(&self.window, move || {
            let ui = ui.upgrade().expect("the window outlives its dialogs");
            let settings = ui.settings.borrow();
            let listening = matches!(
                ui.state.borrow().radios.get(&Transport::LocalSend),
                Some((RadioState::Up, _))
            );
            hulotte_core::diagnostic::Input {
                localsend_enabled: settings.localsend,
                localsend_port: settings.localsend_port,
                localsend_listening: listening,
                download_dir: settings.download_dir.clone(),
                identity_dir: crate::settings::identity_dir(),
                airdrop_enabled: settings.airdrop,
                airdrop_simulation: settings.airdrop_simulation,
            }
        });
    }

    fn show_preferences(self: &Rc<Self>) {
        let current = self.settings.borrow().clone();
        let dialog = adw::PreferencesDialog::new();
        dialog.set_title("Préférences");
        let page = adw::PreferencesPage::new();
        dialog.add(&page);

        let general = adw::PreferencesGroup::builder()
            .title("Cet appareil")
            .build();
        let alias = adw::EntryRow::builder()
            .title("Nom vu par les autres appareils")
            .text(&current.alias)
            .build();
        general.add(&alias);
        let folder = adw::ActionRow::builder()
            .title("Dossier de réception")
            .subtitle(current.download_dir.display().to_string())
            .use_markup(false)
            .build();
        let choose = gtk::Button::builder()
            .label("Choisir…")
            .valign(gtk::Align::Center)
            .build();
        choose.add_css_class("flat");
        folder.add_suffix(&choose);
        folder.set_activatable_widget(Some(&choose));
        general.add(&folder);
        page.add(&general);

        // Theme selection
        let appearance = adw::PreferencesGroup::builder()
            .title("Apparence")
            .build();
        let theme_labels: Vec<&str> = Theme::all().iter().map(|t| t.label()).collect();
        let theme_model = gtk::StringList::new(&theme_labels);
        let theme_row = adw::ComboRow::builder()
            .title("Thème")
            .subtitle("Choisir la variante de couleur de l'application")
            .model(&theme_model)
            .selected(Theme::all().iter().position(|t| *t == current.theme).unwrap_or(0) as u32)
            .build();
        appearance.add(&theme_row);
        page.add(&appearance);

        let localsend = adw::PreferencesGroup::builder()
            .title("LocalSend")
            .description(
                "Échange avec tout appareil qui a l’appli LocalSend (iPhone, Android, Mac, Windows), \
                 sur le même réseau. L’appli LocalSend officielle et Hulotte ne peuvent pas utiliser \
                 le même port en même temps : quittez-la, ou changez le port.",
            )
            .build();
        let localsend_on = adw::SwitchRow::builder()
            .title("Activer LocalSend")
            .active(current.localsend)
            .build();
        let port = adw::SpinRow::with_range(1024.0, 65535.0, 1.0);
        port.set_title("Port");
        port.set_value(f64::from(current.localsend_port));
        localsend_on
            .bind_property("active", &port, "sensitive")
            .sync_create()
            .build();
        localsend.add(&localsend_on);
        localsend.add(&port);
        page.add(&localsend);

        let airdrop = adw::PreferencesGroup::builder()
            .title("AirDrop")
            .description(
                "Échange avec les iPhone, iPad et Mac à proximité, sans appli à installer \
                 sur eux (réglés sur « Tout le monde pendant 10 minutes »). Il faut owly et \
                 une carte Wi-Fi compatible.",
            )
            .build();
        let airdrop_on = adw::SwitchRow::builder()
            .title("Activer AirDrop")
            .active(current.airdrop)
            .build();
        let owly_row = adw::ActionRow::builder()
            .title("owly")
            .use_markup(false)
            .build();
        let detect = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Détecter à nouveau")
            .valign(gtk::Align::Center)
            .build();
        detect.add_css_class("flat");
        let install = gtk::LinkButton::builder()
            .label("Installer owly")
            .uri("https://github.com/t4t5/owly#install")
            .valign(gtk::Align::Center)
            .build();
        owly_row.add_suffix(&install);
        owly_row.add_suffix(&detect);
        // Greyed out without owly: there is nothing to turn on.
        let show_owly = {
            let (owly_row, airdrop_on, install) =
                (owly_row.clone(), airdrop_on.clone(), install.clone());
            move || match hulotte_core::diagnostic::detect_owly() {
                Some(found) => {
                    owly_row.set_subtitle(&format!("Détecté : {}", found.describe()));
                    airdrop_on.set_sensitive(true);
                    airdrop_on.set_subtitle("");
                    install.set_visible(false);
                }
                None => {
                    owly_row.set_subtitle(
                        "Introuvable : installez-le (paquets Fedora, Debian, Ubuntu, Arch, NixOS), \
                         puis détectez à nouveau.",
                    );
                    airdrop_on.set_sensitive(false);
                    airdrop_on.set_subtitle("Indisponible sans owly");
                    install.set_visible(true);
                }
            }
        };
        show_owly();
        detect.connect_clicked(move |_| show_owly());
        airdrop.add(&airdrop_on);
        airdrop.add(&owly_row);
        page.add(&airdrop);

        let chosen_dir = Rc::new(RefCell::new(current.download_dir.clone()));
        {
            let chosen_dir = chosen_dir.clone();
            let folder = folder.clone();
            let window = self.window.clone();
            choose.connect_clicked(move |_| {
                let picker = gtk::FileDialog::builder()
                    .title("Dossier de réception")
                    .initial_folder(&gio::File::for_path(&*chosen_dir.borrow()))
                    .build();
                let chosen_dir = chosen_dir.clone();
                let folder = folder.clone();
                let window = window.clone();
                glib::spawn_future_local(async move {
                    if let Ok(dir) = picker.select_folder_future(Some(&window)).await
                        && let Some(path) = dir.path()
                    {
                        folder.set_subtitle(&path.display().to_string());
                        *chosen_dir.borrow_mut() = path;
                    }
                });
            });
        }

        let ui = Rc::downgrade(self);
        dialog.connect_closed(move |_| {
            let Some(ui) = ui.upgrade() else { return };
            let alias = alias.text().trim().to_string();
            let theme = Theme::all()[theme_row.selected() as usize];
            let new = Settings {
                alias: if alias.is_empty() {
                    current.alias.clone()
                } else {
                    alias
                },
                download_dir: chosen_dir.borrow().clone(),
                localsend: localsend_on.is_active(),
                localsend_port: port.value() as u16,
                airdrop: airdrop_on.is_active(),
                airdrop_simulation: current.airdrop_simulation,
                theme,
            };
            if new == current {
                return;
            }
            if let Err(err) = new.save() {
                ui.toast(&format!("Préférences non enregistrées : {err}"));
            }
            new.apply_theme();
            *ui.settings.borrow_mut() = new;
            ui.restart_backends();
        });
        dialog.present(Some(&self.window));
    }

    fn peer_found(self: &Rc<Self>, peer: Peer) {
        if self.state.borrow().peers.contains_key(&peer.id) {
            return;
        }
        let row = adw::ActionRow::builder()
            .title(&peer.name)
            .use_markup(false)
            .build();
        row.set_subtitle(&match &peer.model {
            Some(model) => format!("{} · {model}", peer.transport.label()),
            None => peer.transport.label().to_string(),
        });
        row.add_prefix(&gtk::Image::from_icon_name(device_icon(
            peer.model.as_deref(),
        )));
        let button = gtk::Button::builder()
            .label("Envoyer…")
            .valign(gtk::Align::Center)
            .build();
        button.add_css_class("flat");
        let ui = Rc::downgrade(self);
        let id = peer.id.clone();
        button.connect_clicked(move |_| {
            if let Some(ui) = ui.upgrade() {
                ui.send_to(id.clone());
            }
        });
        row.add_suffix(&button);
        row.set_activatable_widget(Some(&button));

        self.peers_group.add(&row);
        self.no_peers_row.set_visible(false);
        self.state
            .borrow_mut()
            .peers
            .insert(peer.id.clone(), (peer, row));
    }

    fn peer_lost(&self, id: &PeerId) {
        let mut state = self.state.borrow_mut();
        if let Some((_, row)) = state.peers.remove(id) {
            self.peers_group.remove(&row);
        }
        self.no_peers_row.set_visible(state.peers.is_empty());
    }

    /// Sends the waiting files to `peer`, or asks which files first.
    fn send_to(self: &Rc<Self>, peer: PeerId) {
        let files = std::mem::take(&mut self.state.borrow_mut().pending_files);
        if !files.is_empty() {
            self.banner.set_revealed(false);
            self.start_send(peer, files);
            return;
        }
        let dialog = gtk::FileDialog::builder()
            .title("Fichiers à envoyer")
            .accept_label("Envoyer")
            .build();
        let ui = Rc::downgrade(self);
        let window = self.window.clone();
        glib::spawn_future_local(async move {
            let Ok(model) = dialog.open_multiple_future(Some(&window)).await else {
                return; // Cancelled.
            };
            let files: Vec<PathBuf> = (0..model.n_items())
                .filter_map(|i| model.item(i).and_downcast::<gio::File>())
                .filter_map(|file| file.path())
                .collect();
            if let (Some(ui), false) = (ui.upgrade(), files.is_empty()) {
                ui.start_send(peer, files);
            }
        });
    }

    fn start_send(&self, peer: PeerId, paths: Vec<PathBuf>) {
        let (transfer, name) = {
            let mut state = self.state.borrow_mut();
            state.next_transfer += 1;
            let name = state
                .peers
                .get(&peer)
                .map(|(p, _)| p.name.clone())
                .unwrap_or_else(|| peer.to_string());
            (state.next_transfer, name)
        };
        let what = match paths.as_slice() {
            [one] => one
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            many => plural(many.len(), "fichier", "fichiers"),
        };
        self.add_transfer(
            TransferKey::Send(transfer),
            &format!("{what} → {name}"),
            "En attente de réponse…",
            "send-to-symbolic",
        );
        self.command(Command::Send {
            transfer,
            peer,
            paths,
        });
    }

    fn incoming(self: &Rc<Self>, request: IncomingRequest) {
        let id = request.id;
        let heading = format!(
            "{} veut vous envoyer {}",
            request.sender_name,
            plural(request.files.len(), "fichier", "fichiers")
        );
        let mut body: Vec<String> = request
            .files
            .iter()
            .map(|f| format!("• {} ({})", f.name, format_size(f.size)))
            .collect();
        body.push(String::new());
        body.push(format!("Total : {}", format_size(request.total_size())));

        let dialog = adw::AlertDialog::new(Some(&heading), Some(&body.join("\n")));
        dialog.set_heading_use_markup(false);
        dialog.set_body_use_markup(false);
        dialog.add_responses(&[("decline", "Refuser"), ("accept", "Accepter")]);
        dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("accept"));
        dialog.set_close_response("decline");
        let ui = Rc::downgrade(self);
        dialog.connect_response(None, move |_, response| {
            if let Some(ui) = ui.upgrade() {
                ui.answer(id, response == "accept");
            }
        });
        dialog.present(Some(&self.window));

        if !self.window.is_active() {
            let notification = gio::Notification::new(&heading);
            notification.set_body(Some(&body.join("\n")));
            notification.set_priority(gio::NotificationPriority::High);
            notification.add_button_with_target_value(
                "Refuser",
                "app.answer",
                Some(&(id, false).to_variant()),
            );
            notification.add_button_with_target_value(
                "Accepter",
                "app.answer",
                Some(&(id, true).to_variant()),
            );
            self.app
                .send_notification(Some(&incoming_notification(id)), &notification);
        }

        self.state
            .borrow_mut()
            .incoming
            .insert(id, (request, Some(dialog)));
    }

    /// The user answered, from the dialog or from the notification.
    fn answer(&self, id: u64, accept: bool) {
        let Some((request, dialog)) = self.state.borrow_mut().incoming.remove(&id) else {
            return; // Already answered, or withdrawn.
        };
        self.app.withdraw_notification(&incoming_notification(id));
        if let Some(dialog) = dialog {
            dialog.force_close();
        }
        self.command(Command::Answer { id, accept });
        if accept {
            self.add_transfer(
                TransferKey::Receive(id),
                &format!(
                    "{} ← {}",
                    plural(request.files.len(), "fichier", "fichiers"),
                    request.sender_name
                ),
                "Réception…",
                "folder-download-symbolic",
            );
            self.state.borrow_mut().accepted.insert(id, request);
        }
    }

    fn withdrawn(&self, id: u64) {
        let Some((request, dialog)) = self.state.borrow_mut().incoming.remove(&id) else {
            return;
        };
        self.app.withdraw_notification(&incoming_notification(id));
        if let Some(dialog) = dialog {
            dialog.force_close();
        }
        self.toast(&format!("{} a annulé l’envoi", request.sender_name));
    }

    fn received(&self, id: u64, paths: Vec<PathBuf>) {
        let sender = self
            .state
            .borrow_mut()
            .accepted
            .remove(&id)
            .map(|r| r.sender_name)
            .unwrap_or_default();
        let key = TransferKey::Receive(id);
        self.finish(key, "Reçu");
        if let (Some(first), Some(transfer)) =
            (paths.first(), self.state.borrow().transfers.get(&key))
        {
            let button = gtk::Button::builder()
                .icon_name("folder-open-symbolic")
                .tooltip_text("Afficher dans le dossier")
                .valign(gtk::Align::Center)
                .build();
            button.add_css_class("flat");
            let file = gio::File::for_path(first);
            let window = self.window.clone();
            button.connect_clicked(move |_| {
                gtk::FileLauncher::new(Some(&file)).open_containing_folder(
                    Some(&window),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            });
            transfer.row.add_suffix(&button);
        }
        if !self.window.is_active() {
            let notification = gio::Notification::new("Fichiers reçus");
            notification.set_body(Some(&format!(
                "{} de {sender}",
                plural(paths.len(), "fichier", "fichiers")
            )));
            self.app.send_notification(None, &notification);
        }
    }

    /// Links are offered, never opened unasked.
    fn received_urls(&self, id: u64, urls: Vec<String>) {
        let key = TransferKey::Receive(id);
        self.finish(key, "Lien reçu");
        let state = self.state.borrow();
        let Some(transfer) = state.transfers.get(&key) else {
            return;
        };
        for url in urls {
            let button = gtk::Button::builder()
                .icon_name("web-browser-symbolic")
                .tooltip_text(&url)
                .valign(gtk::Align::Center)
                .build();
            button.add_css_class("flat");
            let window = self.window.clone();
            button.connect_clicked(move |_| {
                gtk::UriLauncher::new(&url).launch(
                    Some(&window),
                    None::<&gio::Cancellable>,
                    |_| {},
                );
            });
            transfer.row.add_suffix(&button);
        }
    }

    fn send_done(&self, transfer: u64) {
        self.finish(TransferKey::Send(transfer), "Envoyé");
    }

    fn add_transfer(&self, key: TransferKey, title: &str, status: &str, icon: &str) {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(status)
            .use_markup(false)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        let bar = gtk::ProgressBar::builder()
            .valign(gtk::Align::Center)
            .width_request(96)
            .build();
        row.add_suffix(&bar);
        self.transfers_group.add(&row);
        self.transfers_group.set_visible(true);
        self.state
            .borrow_mut()
            .transfers
            .insert(key, TransferRow { row, bar });
    }

    fn set_status(&self, key: TransferKey, status: &str) {
        if let Some(t) = self.state.borrow().transfers.get(&key) {
            t.row.set_subtitle(status);
        }
    }

    fn progress(&self, key: TransferKey, done: u64, total: u64, verb: &str) {
        if let Some(t) = self.state.borrow().transfers.get(&key) {
            t.bar.set_fraction(if total == 0 {
                1.0
            } else {
                done as f64 / total as f64
            });
            t.row.set_subtitle(&format!(
                "{} sur {} {verb}",
                format_size(done),
                format_size(total)
            ));
        }
    }

    fn finish(&self, key: TransferKey, status: &str) {
        if let Some(t) = self.state.borrow().transfers.get(&key) {
            t.bar.set_visible(false);
            t.row.set_subtitle(status);
            t.row
                .add_suffix(&gtk::Image::from_icon_name("object-select-symbolic"));
        }
    }

    fn failed(&self, key: TransferKey, reason: &str) {
        if let Some(t) = self.state.borrow().transfers.get(&key) {
            t.bar.set_visible(false);
            t.row.set_subtitle(reason);
            t.row.add_css_class("error");
        }
        self.toast(reason);
    }
}

fn incoming_notification(id: u64) -> String {
    format!("incoming-{id}")
}

fn device_icon(model: Option<&str>) -> &'static str {
    match model {
        Some(m) if m.contains("iPhone") => "phone-symbolic",
        Some(m) if m.contains("iPad") => "tablet-symbolic",
        Some(m) if m.contains("Mac") => "computer-symbolic",
        _ => "network-wireless-symbolic",
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n > 1 { many } else { one })
}
