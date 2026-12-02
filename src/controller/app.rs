//! The window: the Machines tab, one tab per connection, and the first-run home folder.
//!
//! Closing a connection tab logs that machine off cleanly (PLAN.md §1.4); Quit logs every
//! machine off first. The machine list's Add machine is a short run of prompts until its
//! own dialog is designed (mockup 4).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::connection::{self, ConnectionController, PlaceEvent};
use super::log::LogStore;
use super::machines::ProbeSummary;
use super::machines::{suggest_id, validate_id, MachineRow, MachinesController, NewMachine};
use super::{
    ids, not_empty, ChoiceSpec, Controller, Effect, FieldKind, FormValues, ServiceKind, TabColor,
    TextSpec,
};
use crate::model::config;
use crate::model::job::{Job, Notify};
use crate::model::probe::probe_job;
use crate::model::session::Sessions;
use crate::model::settings::Settings;

/// Which tab is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Machines,
    /// SSH login keys (controller::ssh_keys).
    Keys,
    Connection(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Once, when the window is up: the setup on the first run.
    Start,
    HomePicked(Option<PathBuf>),
    /// Open the setup (Set up...): home folder, folders, starter keys, passwords, permissions.
    Setup,
    SetupAnswered(Option<FormValues>),
    /// After the setup with no machines yet: Add a machine (0), Later.
    SetupFirstAnswered(usize),
    ShowMachines,
    ShowKeys,
    /// An action on the Keys tab.
    Keys(super::ssh_keys::Action),
    SelectTab(usize),
    /// Open (or show) a machine's tab.
    OpenMachine(String),
    /// Close a connection tab, logging the machine off.
    CloseTab(usize),
    AddMachine,
    AddAddressAnswered(Option<String>),
    AddServiceChosen(usize),
    /// The answer to what the probe found: add with those services, choose one, cancel.
    AddFoundAnswered(usize),
    AddNameAnswered(Option<String>),
    RemoveMachine(String),
    RemoveConfirmed(bool),
    /// Open a machine's settings form (Machines tab, or the machine's header).
    EditMachine(String),
    MachineFormAnswered(Option<FormValues>),
    /// Open the app's Options form.
    EditOptions,
    OptionsAnswered(Option<FormValues>),
    DisconnectAll,
    /// The computer is about to sleep: log every machine off, to connect again when used.
    Sleep,
    /// The computer woke: check connections before use; queues the sleep stopped go on.
    Wake,
    /// Give a machine's tab another colour (from its tab's context menu).
    SetColor(String, TabColor),
    Quit,
    /// An action for a connection tab.
    Conn(usize, connection::Action),
}

/// The services Add machine offers, in order.
const ADD_SERVICES: [ServiceKind; 12] = [
    ServiceKind::Ftp,
    ServiceKind::Smb,
    ServiceKind::Ssh,
    ServiceKind::Telnet,
    ServiceKind::Rexec,
    ServiceKind::Rsh,
    ServiceKind::Rlogin,
    ServiceKind::Nfs,
    ServiceKind::Afp,
    ServiceKind::Http,
    ServiceKind::Gopher,
    ServiceKind::Demo,
];

/// A machine being added: its address, then what the probe found or the service chosen.
struct Adding {
    address: String,
    kind: Option<ServiceKind>,
    probe: Option<Job<crate::model::probe::Report>>,
    found: Option<ProbeSummary>,
}

pub struct AppController {
    dir: PathBuf,
    settings: Settings,
    machines: MachinesController,
    sessions: Sessions,
    notify: Arc<dyn Notify>,
    tabs: Vec<ConnectionController>,
    active: Tab,
    log: LogStore,
    closing: Vec<Job<()>>,
    quitting: bool,
    adding: Option<Adding>,
    removing: Option<String>,
    editing: Option<String>,
    keys: super::ssh_keys::KeysController,
    /// The folders the open setup form offers to pin.
    setup: Option<super::setup::Offered>,
}

impl AppController {
    /// Load settings and machines from `dir` (normally [`default_dir`]).
    pub fn open(dir: &Path, notify: Arc<dyn Notify>) -> anyhow::Result<Self> {
        Ok(AppController {
            dir: dir.to_path_buf(),
            settings: Settings::load(dir)?,
            machines: MachinesController::open(dir)?,
            sessions: Sessions::new(),
            notify: Arc::clone(&notify),
            tabs: Vec::new(),
            active: Tab::Machines,
            log: LogStore::default(),
            closing: Vec::new(),
            quitting: false,
            adding: None,
            removing: None,
            editing: None,
            keys: super::ssh_keys::KeysController::new(
                crate::model::keystore::dir_in(dir),
                Arc::clone(&notify),
            ),
            setup: None,
        })
    }

    pub fn active(&self) -> Tab {
        self.active
    }

    pub fn tabs(&self) -> &[ConnectionController] {
        &self.tabs
    }

    pub fn tab(&self, i: usize) -> Option<&ConnectionController> {
        self.tabs.get(i)
    }

    pub fn machines(&self) -> Vec<MachineRow> {
        self.machines.rows(&self.sessions)
    }

    pub fn keys(&self) -> Vec<super::ssh_keys::KeyRow> {
        self.keys.rows(&self.machines)
    }

    /// The Keys tab's background work, for the status line.
    pub fn keys_busy(&self) -> Option<String> {
        self.keys.busy()
    }

    pub fn log(&self) -> &LogStore {
        &self.log
    }

    pub fn home_folder(&self) -> Option<&Path> {
        self.settings.home_folder.as_deref()
    }

    fn home_or_fallback(&self) -> PathBuf {
        self.settings
            .home_folder
            .clone()
            .or_else(dirs::document_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Carry out the setup's answers: the home folder, pins, password default, starter keys.
    fn finish_setup(&mut self, a: super::setup::Answer) -> Vec<Effect> {
        if let Err(e) = std::fs::create_dir_all(&a.home) {
            return vec![Effect::Message(format!(
                "Could not make the home folder {}: {e}",
                a.home.display()
            ))];
        }
        self.settings.home_folder = Some(a.home);
        let pins = &mut self.settings.pinned_places;
        pins.retain(|p| !a.unpin.contains(p));
        for p in a.pin {
            if !pins.contains(&p) {
                pins.push(p);
            }
        }
        self.settings.passwords_in_os_store = a.passwords_in_os_store;
        self.settings.setup_done = true;
        let mut out = self.save_settings();
        for t in &mut self.tabs {
            t.set_local_places(
                self.settings.pinned_places.clone(),
                self.settings.recent_places.clone(),
            );
        }
        for (name, kind) in a.keys {
            if !self.keys.has(name) {
                self.keys.make(name, kind, "legcon");
            }
        }
        if self.machines.machines_empty() {
            out.push(super::setup::first_machine());
        }
        out
    }

    fn save_settings(&mut self) -> Vec<Effect> {
        match self.settings.save(&self.dir) {
            Ok(()) => Vec::new(),
            Err(e) => vec![Effect::Message(format!(
                "Could not save the settings: {e:#}"
            ))],
        }
    }

    fn open_machine(&mut self, id: &str) -> Vec<Effect> {
        if let Some(i) = self.tabs.iter().position(|t| t.machine_id() == id) {
            self.active = Tab::Connection(i);
            return Vec::new();
        }
        let Some(m) = self.machines.get(id).cloned() else {
            return vec![Effect::Message(format!("No machine called {id}."))];
        };
        let home = self.home_or_fallback();
        let mut tab = ConnectionController::new(
            m,
            &home,
            self.settings.recent_places.clone(),
            self.settings.pinned_places.clone(),
            self.sessions.clone(),
            Arc::clone(&self.notify),
        )
        .with_keys_dir(self.dir.join("keys"));
        tab.set_queue_prefs(self.queue_prefs());
        tab.set_link_prefs(self.link_prefs());
        // Opening a machine is wanting it: its top area connects (D51).
        let out = tab.open_top();
        self.tabs.push(tab);
        self.active = Tab::Connection(self.tabs.len() - 1);
        out
    }

    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let mut tab = self.tabs.remove(i);
        self.closing.extend(tab.begin_shell_close());
        self.closing.extend(tab.begin_disconnect());
        self.active = match self.active {
            Tab::Connection(a) if a == i => {
                if self.tabs.is_empty() {
                    Tab::Machines
                } else {
                    Tab::Connection(i.min(self.tabs.len() - 1))
                }
            }
            Tab::Connection(a) if a > i => Tab::Connection(a - 1),
            other => other,
        };
    }

    fn disconnect_all(&mut self) {
        for tab in &mut self.tabs {
            self.closing.extend(tab.begin_shell_close());
            self.closing.extend(tab.begin_disconnect());
        }
    }

    /// Save what a tab changed (its layout, its places).
    fn absorb(&mut self, i: usize) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(tab) = self.tabs.get_mut(i) else {
            return out;
        };
        let id = tab.machine_id().to_string();
        let layout = tab.take_layout_change();
        let events = tab.take_place_events();
        let remote_places = tab.take_remote_places();
        if let Some((key, forget)) = tab.take_key_login_change() {
            if let Err(e) = self.machines.set_key_login(&id, key, forget) {
                out.push(Effect::Message(e));
            }
        }
        if let Some(mins) = tab.take_clock_change() {
            if let Err(e) = self.machines.set_clock_offset(&id, mins) {
                out.push(Effect::Message(e));
            }
        }
        if let Some(services) = tab.take_services_change() {
            if let Err(e) = self.machines.set_services(&id, services) {
                out.push(Effect::Message(e));
            }
        }
        if let Some(k) = tab.take_host_key_change() {
            if let Err(e) = self.machines.set_host_key(&id, k) {
                out.push(Effect::Message(e));
            }
        }
        if let Some(l) = layout {
            if let Err(e) = self.machines.set_layout(&id, l) {
                out.push(Effect::Message(e));
            }
        }
        if let Some((pins, recent)) = remote_places {
            if let Err(e) = self.machines.set_places(&id, pins, recent) {
                out.push(Effect::Message(e));
            }
        }
        if !events.is_empty() {
            for e in events {
                match e {
                    PlaceEvent::Visited(p) => self.settings.add_recent(p),
                    PlaceEvent::Pinned(p, on) => self.settings.set_pinned(p, on),
                }
            }
            // Every tab shows the same local places.
            for t in &mut self.tabs {
                t.set_local_places(
                    self.settings.pinned_places.clone(),
                    self.settings.recent_places.clone(),
                );
            }
            out.extend(self.save_settings());
        }
        out
    }
}

impl AppController {
    fn link_prefs(&self) -> connection::LinkPrefs {
        connection::LinkPrefs {
            reconnect: self.settings.reconnect,
            resume_queue: self.settings.resume_queue,
            keepalive_secs: self.settings.keepalive_secs,
            idle_logoff_mins: self.settings.idle_logoff_mins,
        }
    }

    fn queue_prefs(&self) -> connection::QueuePrefs {
        connection::QueuePrefs {
            ask_over: self.settings.queue_ask_over,
            checksum: self.settings.verify_checksum,
            on_existing: self.settings.on_existing,
        }
    }

    fn save_machine_form(&mut self, id: String, values: FormValues) -> Vec<Effect> {
        match self.machines.edit(&id, &values) {
            Ok(m) => {
                let name = m.name.clone();
                let mut live = false;
                for t in self.tabs.iter_mut().filter(|t| t.machine_id() == id) {
                    live |= t.machine_edited(m.clone());
                }
                self.log.info(format!("Saved the settings for {name}."));
                if live {
                    return vec![Effect::Message(format!(
                        "Saved. {name} is connected with the old settings; they apply when you connect again."
                    ))];
                }
                Vec::new()
            }
            Err(e) => {
                // Show the form again with what the user typed, and say why.
                let Some(spec) = self.machines.form(&id) else {
                    return vec![Effect::Message(e)];
                };
                let spec = super::machine_form::refill(spec, &values);
                self.editing = Some(id);
                vec![Effect::Message(e), Effect::Form(spec)]
            }
        }
    }
}

fn service_choice(why: &str) -> Effect {
    Effect::Choose(ChoiceSpec {
        purpose: "machines.add.service",
        title: "Add machine".into(),
        message: format!("{why}Which service does it offer for files?"),
        choices: ADD_SERVICES
            .iter()
            .map(|k| k.label().to_string())
            .chain(["Cancel".to_string()])
            .collect(),
        dismiss: ADD_SERVICES.len(),
    })
}

impl Controller for AppController {
    type Action = Action;

    fn apply(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::Start => {
                if self.settings.home_folder.is_none() {
                    return self.apply(Action::Setup);
                }
            }
            Action::Setup => {
                let keys = &self.keys;
                let (spec, offered) = super::setup::form(&self.settings, |n| keys.has(n));
                self.setup = Some(offered);
                return vec![Effect::Form(spec)];
            }
            Action::SetupAnswered(None) => self.setup = None,
            Action::SetupAnswered(Some(values)) => {
                let offered = self.setup.take().unwrap_or_default();
                return self.finish_setup(super::setup::read(&values, &offered));
            }
            Action::SetupFirstAnswered(0) => return self.apply(Action::AddMachine),
            Action::SetupFirstAnswered(_) => {}
            Action::HomePicked(path) => {
                // Cancelled: use Documents for now and ask again next start.
                if let Some(p) = path {
                    self.settings.home_folder = Some(p);
                    return self.save_settings();
                }
            }
            Action::ShowMachines => self.active = Tab::Machines,
            Action::ShowKeys => {
                self.active = Tab::Keys;
                return self
                    .keys
                    .apply(super::ssh_keys::Action::Refresh, &mut self.machines);
            }
            Action::Keys(a) => {
                let out = self.keys.apply(a, &mut self.machines);
                for n in self.keys.take_notes() {
                    self.log.info(n);
                }
                return out;
            }
            Action::SelectTab(i) if i < self.tabs.len() => self.active = Tab::Connection(i),
            Action::SelectTab(_) => {}
            Action::OpenMachine(id) => return self.open_machine(&id),
            Action::CloseTab(i) => self.close_tab(i),
            Action::AddMachine => {
                self.adding = None;
                return vec![Effect::AskText(TextSpec {
                    purpose: "machines.add.address",
                    title: "Add machine".into(),
                    prompt: "Address (host name or IP):".into(),
                    initial: String::new(),
                    ok_label: "Next".into(),
                    validator: not_empty,
                })];
            }
            Action::AddAddressAnswered(None) => {}
            Action::AddAddressAnswered(Some(addr)) => {
                // Nothing is asked until the probe has looked at what the machine offers.
                let address = addr.trim().to_string();
                self.log
                    .info(format!("Looking at what {address} offers..."));
                self.adding = Some(Adding {
                    probe: Some(probe_job(&address, Arc::clone(&self.notify))),
                    address,
                    kind: None,
                    found: None,
                });
            }
            Action::AddFoundAnswered(choice) => {
                let Some(a) = self.adding.as_mut() else {
                    return Vec::new();
                };
                match (choice, &a.found) {
                    (0, Some(f)) if !f.services.is_empty() => {
                        a.kind = Some(f.services[0].0);
                        return vec![name_prompt(&a.address)];
                    }
                    (1, _) => {
                        a.found = None;
                        return vec![service_choice("")];
                    }
                    _ => self.adding = None,
                }
            }
            Action::AddServiceChosen(i) => {
                let Some(a) = self.adding.as_mut() else {
                    return Vec::new();
                };
                let Some(&kind) = ADD_SERVICES.get(i) else {
                    self.adding = None;
                    return Vec::new();
                };
                a.kind = Some(kind);
                return vec![name_prompt(&a.address)];
            }
            Action::AddNameAnswered(None) => self.adding = None,
            Action::AddNameAnswered(Some(name)) => {
                let Some(Adding {
                    address,
                    kind: Some(kind),
                    found,
                    ..
                }) = self.adding.take()
                else {
                    return Vec::new();
                };
                let services = match &found {
                    Some(f) if f.services.first().map(|s| s.0) == Some(kind) => {
                        f.services.iter().map(|s| s.0).collect()
                    }
                    _ => vec![kind],
                };
                let new = NewMachine {
                    id: name.trim().to_string(),
                    address,
                    services,
                    user: String::new(),
                    password: None,
                };
                let id = new.id.clone();
                let added = self.machines.add(new).and_then(|()| match &found {
                    Some(f) => self.machines.apply_probe(&id, f),
                    None => Ok(()),
                });
                return match added {
                    Ok(()) => {
                        self.log.info(format!("Added {id}."));
                        Vec::new()
                    }
                    Err(e) => vec![Effect::Message(e)],
                };
            }
            Action::RemoveMachine(id) => {
                self.removing = Some(id.clone());
                return vec![Effect::Confirm(super::ConfirmSpec {
                    purpose: "machines.remove",
                    title: "Remove machine".into(),
                    message: format!("Remove {id} and its saved settings and password?"),
                    confirm_label: "Remove".into(),
                    destructive: true,
                })];
            }
            Action::RemoveConfirmed(yes) => {
                let Some(id) = self.removing.take() else {
                    return Vec::new();
                };
                if !yes {
                    return Vec::new();
                }
                if let Some(i) = self.tabs.iter().position(|t| t.machine_id() == id) {
                    self.close_tab(i);
                }
                if let Err(e) = self.machines.remove(&id) {
                    return vec![Effect::Message(e)];
                }
            }
            Action::EditMachine(id) => {
                let Some(mut spec) = self.machines.form(&id) else {
                    return vec![Effect::Message(format!("No machine called {id}."))];
                };
                // A machine with no password yet keeps one where the setup said.
                let no_password = spec.fields.iter().any(|f| {
                    f.id == ids::MS_PASSWORD && f.kind == FieldKind::Secret(String::new())
                });
                if no_password && self.settings.passwords_in_os_store {
                    if let Some(f) = spec.fields.iter_mut().find(|f| f.id == ids::MS_OS_STORE) {
                        f.kind = FieldKind::Check(true);
                    }
                }
                self.editing = Some(id);
                return vec![Effect::Form(spec)];
            }
            Action::MachineFormAnswered(None) => self.editing = None,
            Action::MachineFormAnswered(Some(values)) => {
                let Some(id) = self.editing.take() else {
                    return Vec::new();
                };
                return self.save_machine_form(id, values);
            }
            Action::EditOptions => {
                return vec![Effect::Form(super::options::form(&self.settings))];
            }
            Action::OptionsAnswered(None) => {}
            Action::OptionsAnswered(Some(values)) => {
                if let Err(e) = super::options::apply(&mut self.settings, &values) {
                    return vec![Effect::Message(e)];
                }
                let (prefs, link) = (self.queue_prefs(), self.link_prefs());
                for t in &mut self.tabs {
                    t.set_queue_prefs(prefs);
                    t.set_link_prefs(link);
                }
                return self.save_settings();
            }
            Action::DisconnectAll => self.disconnect_all(),
            Action::Sleep => {
                self.log
                    .info("This computer is going to sleep: logging every machine off.");
                for tab in &mut self.tabs {
                    self.closing.extend(tab.begin_suspend());
                }
            }
            Action::Wake => {
                self.sessions.woke();
                let mut out = Vec::new();
                for t in &mut self.tabs {
                    out.extend(t.woke());
                }
                return out;
            }
            Action::SetColor(id, color) => {
                if let Err(e) = self.machines.set_color(&id, color) {
                    return vec![Effect::Message(e)];
                }
                for t in self.tabs.iter_mut().filter(|t| t.machine_id() == id) {
                    t.set_color(color);
                }
            }
            Action::Quit => {
                self.quitting = true;
                self.disconnect_all();
                if self.closing.is_empty() {
                    return vec![Effect::Quit];
                }
            }
            Action::Conn(i, a) => {
                let Some(tab) = self.tabs.get_mut(i) else {
                    return Vec::new();
                };
                let mut out = tab.apply(a);
                out.extend(self.absorb(i));
                return out;
            }
        }
        Vec::new()
    }

    fn tick(&mut self) -> Vec<Effect> {
        let mut out = Vec::new();
        for i in 0..self.tabs.len() {
            let effects = self.tabs[i].tick();
            out.extend(effects);
            out.extend(self.absorb(i));
        }
        self.closing.retain(|j| j.is_running());
        out.extend(self.probe_done());
        out.extend(self.keys.tick());
        for n in self.keys.take_notes() {
            self.log.info(n);
        }
        self.log.extend_from_capture(super::log::capture::drain());
        if self.quitting {
            // Nothing may stop the app closing: problems while logging off go to the log.
            let log = &mut self.log;
            out.retain(|e| match e {
                Effect::Message(m) => {
                    log.warn(m.clone());
                    false
                }
                _ => true,
            });
        }
        if self.quitting && self.closing.is_empty() {
            self.quitting = false;
            out.push(Effect::Quit);
        }
        out
    }
}

impl AppController {
    /// When Add machine's probe finishes: what it found, or the plain service question.
    fn probe_done(&mut self) -> Vec<Effect> {
        let Some(a) = self.adding.as_mut() else {
            return Vec::new();
        };
        let Some(r) = a.probe.as_ref().and_then(super::job_outcome) else {
            return Vec::new();
        };
        a.probe = None;
        match r {
            Ok(report) => {
                let f = ProbeSummary::from(&report);
                if f.services.is_empty() {
                    return vec![service_choice(&format!("{}\n\n", f.message()))];
                }
                let msg = f.message();
                a.found = Some(f);
                vec![Effect::Choose(ChoiceSpec {
                    purpose: "machines.add.found",
                    title: "Add machine".into(),
                    message: msg,
                    choices: vec![
                        "Add with these".into(),
                        "Choose a service".into(),
                        "Cancel".into(),
                    ],
                    dismiss: 2,
                })]
            }
            Err(e) => vec![service_choice(&format!(
                "Could not look at {}: {e}\n\n",
                a.address
            ))],
        }
    }
}

fn name_prompt(address: &str) -> Effect {
    Effect::AskText(TextSpec {
        purpose: "machines.add.name",
        title: "Add machine".into(),
        prompt: "Name for this machine:".into(),
        initial: suggest_id(address),
        ok_label: "Add".into(),
        validator: validate_id,
    })
}

/// The config folder the app uses (`LEGCON_CONFIG_DIR` overrides it).
pub fn default_dir() -> PathBuf {
    config::dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::job::NoNotify;

    fn app(dir: &Path) -> AppController {
        AppController::open(dir, Arc::new(NoNotify)).unwrap()
    }

    #[test]
    fn first_run_sets_up_then_remembers_it() {
        use crate::controller::FieldValue;
        let dir = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let mut a = app(dir.path());
        let Effect::Form(spec) = a.apply(Action::Start).remove(0) else {
            panic!("the first run opens the setup");
        };
        assert_eq!(spec.purpose, super::super::setup::PURPOSE);
        let mut v = spec.initial();
        let home = work.path().join("Retro");
        v.set(
            ids::SETUP_HOME,
            FieldValue::Text(home.display().to_string()),
        );
        v.set(ids::SETUP_PASSWORDS, FieldValue::Choice(1));
        for (id, _, _, _) in super::super::setup::STARTER_KEYS {
            v.set(id, FieldValue::Check(false));
        }
        let pinned = spec
            .fields
            .iter()
            .find(|f| f.id == ids::SETUP_PINS[0])
            .map(|f| f.id);
        if let Some(id) = pinned {
            v.set(id, FieldValue::Check(true));
        }
        let out = a.apply(Action::SetupAnswered(Some(v)));
        // No machines yet: offer the first one.
        assert!(
            matches!(&out[..], [Effect::Choose(c)] if c.purpose == super::super::setup::FIRST_PURPOSE),
            "{out:?}"
        );
        assert!(home.is_dir(), "the home folder is made");
        let mut b = app(dir.path());
        assert!(b.apply(Action::Start).is_empty(), "set up once");
        assert_eq!(b.home_folder(), Some(home.as_path()));
        assert!(b.settings.passwords_in_os_store);
        assert_eq!(
            b.settings.pinned_places.len(),
            usize::from(pinned.is_some())
        );
    }

    #[test]
    fn add_open_close_and_quit() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut a = app(dir.path());
        a.apply(Action::HomePicked(Some(home.path().to_path_buf())));
        a.apply(Action::AddMachine);
        // The probe runs first; `.invalid` never resolves, so the plain question follows.
        assert!(a
            .apply(Action::AddAddressAnswered(Some("demo.invalid".into())))
            .is_empty());
        let mut asked = Vec::new();
        for _ in 0..600 {
            asked = a.tick();
            if !asked.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            matches!(&asked[..], [Effect::Choose(c)] if c.purpose == "machines.add.service" && c.message.contains("Could not look at demo.invalid")),
            "{asked:?}"
        );
        let demo = ADD_SERVICES
            .iter()
            .position(|k| *k == ServiceKind::Demo)
            .unwrap();
        match &a.apply(Action::AddServiceChosen(demo))[0] {
            Effect::AskText(t) => assert_eq!(t.initial, "demo"),
            e => panic!("{e:?}"),
        }
        a.apply(Action::AddNameAnswered(Some("sparc".into())));
        assert_eq!(a.machines()[0].services, "Demo");
        a.apply(Action::OpenMachine("sparc".into()));
        a.apply(Action::OpenMachine("sparc".into()));
        assert_eq!(a.tabs().len(), 1);
        assert_eq!(a.active(), Tab::Connection(0));
        a.apply(Action::Conn(0, connection::Action::Swap));
        let saved = MachinesController::open(dir.path()).unwrap();
        assert!(saved.get("sparc").unwrap().layout.swapped);
        a.apply(Action::Conn(0, connection::Action::Connect));
        for _ in 0..400 {
            a.tick();
            if a.tab(0).unwrap().can_disconnect() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(a.tab(0).unwrap().can_disconnect());
        // A copy that finished leaves nothing that holds up the quit.
        for _ in 0..400 {
            a.tick();
            if a.tab(0)
                .unwrap()
                .remote_rows()
                .iter()
                .any(|r| r.name == ".profile")
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        a.apply(Action::Conn(
            0,
            connection::Action::Copy(connection::Side::Remote, vec![".profile".into()]),
        ));
        for _ in 0..400 {
            a.tick();
            if home.path().join(".profile").is_file() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            home.path().join(".profile").is_file(),
            "{}",
            a.tab(0).unwrap().transfers_text()
        );
        assert!(a.apply(Action::Quit).is_empty());
        let mut quit = false;
        for _ in 0..400 {
            if a.tick().contains(&Effect::Quit) {
                quit = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(quit, "quit waits for the log-off, then quits");
        assert_eq!(a.sessions.connected(), Vec::<String>::new());
    }
}
