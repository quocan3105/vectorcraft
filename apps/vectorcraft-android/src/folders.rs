//! What the app keeps for the user, in its private folder: the same files and subfolders as the desktop app beside its
//! preferences (`apps/vectorcraft/src/prefs_dir.rs`), and the preferences file itself.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use craft::settings::{Location, OpenOptions, SaveStatus, SettingsStore, SharedSettings};
use vectorcraft_engine::Session;
use vectorcraft_ui_egui::{AppSettings, VectorcraftApp, from_app};

/// Has the engine read and keep what a new session takes from `private`, before the app is made.
pub(crate) fn attach_before(session: &mut Session, private: &Path) {
    // Before the preferences and the color settings, which may name one of the profiles.
    session.attach_profile_store(private.join("Color Profiles"));
    session.attach_color_settings(private.join("Color Settings.json"));
    // The stored plug-ins load on worker threads while the window shows. Android has no key store the engine reaches:
    // what a plug-in is granted holds until the app ends.
    session.load_plugins_in_background(true);
    session.attach_plugin_store(private.join("Plug-ins"));
    session.attach_scripts_dir(private.join("Scripts"));
    session.attach_startup_scripts_dir(private.join("Startup Scripts"));
    session.attach_metadata_templates_dir(private.join("Metadata Templates"));
    session.attach_new_doc_profiles(private.join("New Document Profiles"));
    session.attach_proof_setups(private.join("Proof Setups"));
    session.attach_script_data(private.join("Script Data"));
}

/// What comes back once the preferences are loaded: presets, libraries and Data Recovery.
pub(crate) fn attach_after(app: &mut VectorcraftApp, private: &Path) {
    let folder = |name: &str| Some(private.join(name).to_string_lossy().into_owned());
    let session = &mut app.session;
    session.load_plugins_in_background(false);
    session.attach_pdf_preset_store(private.join("PDF Presets"));
    session.attach_custom_dictionary(private.join("Custom Dictionary.txt"));
    session.attach_arrowheads_file(private.join(vectorcraft_engine::cmd::arrowheads::FILE_NAME).to_string_lossy().into_owned());
    session.attach_bevels_file(private.join(vectorcraft_engine::cmd::bevels::FILE_NAME).to_string_lossy().into_owned());
    session.swatch_libraries.set_user_dir(folder("Swatches"));
    session.style_libraries.set_user_dir(folder("Graphic Styles"));
    session.symbol_libraries.set_user_dir(folder("Symbols"));
    session.brush_libraries.set_user_dir(folder("Brushes"));
    session.libraries.set_dir(folder("Libraries"));
    session.recovery.set_default_folder(folder("Data Recovery"));
    // With the user's libraries listed, the persistent library panels reopen.
    vectorcraft_ui_egui::panels::library_panel::restore(app);
}

/// The preferences file, `config.toml` in the private folder.
pub(crate) struct Preferences {
    store: SharedSettings<AppSettings>,
    sampled: Instant,
    /// The app has been told that its changes are not kept.
    warned: bool,
}

impl Preferences {
    /// How often the interface's state is compared with the file's.
    const SAMPLE_EVERY: Duration = Duration::from_secs(2);

    pub(crate) fn open(private: PathBuf) -> Self {
        let (store, report) = SettingsStore::open_with(OpenOptions::new(Location::Dir(private)));
        if report.has_problems() {
            log::warn!("the preferences were not read as saved: {report:?}");
        }
        Self { store: SharedSettings::new(store), sampled: Instant::now(), warned: false }
    }

    /// The store the host's settings sections live in.
    pub(crate) fn shared(&self) -> SharedSettings<AppSettings> {
        self.store.clone()
    }

    /// Gives `app` the saved preferences and interface state.
    pub(crate) fn restore(&self, app: &mut VectorcraftApp) {
        let ui = self.store.lock().get().ui.clone();
        app.ui = ui.sanitized();
        vectorcraft_ui_egui::prefs_dialog::restore(app);
        vectorcraft_ui_egui::workspaces::sync_units(app);
    }

    /// Once a frame: keeps what changed. Returns when it wants to run again.
    pub(crate) fn tick(&mut self, app: &mut VectorcraftApp, now: Instant) -> Option<Instant> {
        let confirmed = app.take_prefs_changed();
        let mut store = self.store.lock();
        if confirmed || now.duration_since(self.sampled) >= Self::SAMPLE_EVERY {
            self.sampled = now;
            store.set(from_app(app));
        }
        let tick = store.tick(now);
        if let SaveStatus::Failed(error) = tick.status
            && !std::mem::replace(&mut self.warned, true)
        {
            app.status(format!("Changes to the preferences are not being saved: {error}"));
        }
        tick.next_deadline
    }

    /// Writes everything now: Android may end the app before it is seen again.
    pub(crate) fn flush(&self, app: &VectorcraftApp) {
        let mut store = self.store.lock();
        store.set(from_app(app));
        if let Err(error) = store.flush() {
            log::warn!("the preferences were not saved: {error}");
        }
    }
}
