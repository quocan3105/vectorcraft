//! The Android shell around the app: start-up, the frame's tablet input, files from the system picker, and the bar over
//! the canvas.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use craft::behavior::PointerSample;
use craft::host::AppInfo;
use craft::host::target::{Caps, ShellInfo};
use craft::ui::InstallSpec;
use craft::ui::runtime::pen::PenSource;
use craft::ui::shell::embed;
use craft::window::system::SystemWindows;
use vectorcraft_engine::Session;
use vectorcraft_ui_egui::graphics::GraphicsLoss;
use vectorcraft_ui_egui::{VectorcraftApp, os_window, touch};

use crate::bar::{Bar, Pressed};
use crate::bridge::TabletFiles;
use crate::cores::Cores;
use crate::folders::{self, Preferences};
use crate::input::{Input, Pen, Pipe, Source};
use crate::viewport_lock::{Placement, ViewportLock};

/// The interface sizes UI − and UI + step through, in percent: the ones Preferences › User Interface › UI Scaling takes.
const SIZES: std::ops::RangeInclusive<u32> = 75..=200;

/// Writes the log to stderr, which android-activity passes on to logcat.
struct Logcat;

impl log::Log for Logcat {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[{}] {}: {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

/// Keeps why the app stopped in `crash.txt`, which `MainActivity` shows at the next start.
fn keep_panics(private: &Path) {
    let report = private.join("crash.txt");
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("VectorCraft internal error: {info}");
        let _ = std::fs::write(&report, format!("VectorCraft {}: {info}\n", env!("CARGO_PKG_VERSION")));
        before(info);
    }));
}

/// Runs the app until its window closes.
pub(crate) fn run(app: android_activity::AndroidApp) {
    if log::set_logger(&Logcat).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let private = app.internal_data_path().unwrap_or_else(std::env::temp_dir);
    let shared = app.external_data_path().unwrap_or_else(|| private.clone());
    keep_panics(&private);
    // Before any clipboard, font scan or drawing, as the desktop app sets them.
    vectorcraft_ui_egui::sysclip::register_formats();
    vectorcraft_text::set_app_font_dir(private.join("Fonts"));
    vectorcraft_text::set_platform_font_files(system_fonts);
    // DWG stays off, and opening or saving one says so. The desktop app converts them in a second copy of itself, which
    // an APK's library cannot start, and craft-dwg rules out `allow_in_process` for files from outside: a hostile one can
    // end the app with every open drawing. DXF needs no worker.

    let mut options = eframe::NativeOptions {
        android_app: Some(app),
        // The app has its own fallback fonts, as on the desktop.
        system_font_fallback: false,
        persist_window: false,
        ..Default::default()
    };
    // A frame a refresh, without tearing: 120 Hz once `MainActivity` has picked that display mode.
    options.wgpu_options.surface.present_mode = eframe::wgpu::PresentMode::AutoVsync;
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup {
        create.power_preference = eframe::wgpu::PowerPreference::HighPerformance;
        create.instance_descriptor.backends = eframe::wgpu::Backends::VULKAN | eframe::wgpu::Backends::GL;
    }
    let result = eframe::run_native("VectorCraft", options, Box::new(move |cc| Ok(Box::new(Shell::new(cc, &private, shared)?))));
    if let Err(error) = result {
        log::error!("VectorCraft could not start: {error}");
    }
}

/// Android's fonts, which stand in none of the folders a Linux desktop has.
fn system_fonts() -> Vec<String> {
    ["/system/fonts", "/product/fonts"]
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder).ok())
        .flat_map(|entries| entries.filter_map(|entry| entry.ok()?.path().into_os_string().into_string().ok()))
        .collect()
}

struct Shell {
    app: VectorcraftApp,
    preferences: Preferences,
    files: Arc<TabletFiles>,
    pipe: Option<Pipe>,
    input: Input,
    pen: PenSource,
    /// The pen's last reading: where it lifts, the canvas needs the same end and tilt without pressure.
    last_pen: Option<Pen>,
    loss: GraphicsLoss,
    /// An answer may wait in `Inbox/`.
    look: bool,
    /// Files to open, once no file dialog is up and the plug-ins that may read them have loaded.
    to_open: Vec<PathBuf>,
    lock: ViewportLock,
    bar: Bar,
    cores: Option<Cores>,
    /// The graphics processor and what drives it, for the frame counter.
    graphics: String,
    last_frame: Instant,
    frame_ms: f32,
}

/// The pen's reading as the canvas takes it, with `pressure`.
fn sample(pen: Pen, pressure: f32) -> PointerSample {
    let mut sample = PointerSample::new(pressure);
    sample.tilt = pen.tilt.map(f32::to_radians);
    sample.eraser = pen.eraser;
    // The S Pen does not measure its turn about its own axis.
    sample.with_rotation(None)
}

impl Shell {
    fn new(cc: &eframe::CreationContext<'_>, private: &Path, shared: PathBuf) -> Result<Self, String> {
        let ctx = &cc.egui_ctx;
        let first_run = !private.join("config.toml").exists();
        let files = Arc::new(TabletFiles::new(shared));
        let preferences = Preferences::open(private.to_path_buf());

        // One window, which the system places: panels and dialogs float inside it.
        let shell_info = ShellInfo::current();
        let caps = shell_info.caps.difference(Caps::VIEWPORTS | Caps::WINDOW_COMMANDS | Caps::SCREEN_CAPTURE);
        let links = Arc::clone(&files);
        let spec =
            InstallSpec::new(shell_info.caps(caps), Arc::new(SystemWindows)).app_id(os_window::app_id()).open_links(move |url| links.open_url(url));
        let pen = PenSource::default();
        let mut services = crate::services::services(&files);
        let spec = vectorcraft_ui_egui::stylus::share_pen(spec, &mut services, Some(pen.clone()));
        let host = craft::host::Host::builder(AppInfo { id: os_window::SETTINGS_APP_ID, name: os_window::name(), version: os_window::version() })
            .i18n(vectorcraft_ui_egui::i18n::shared())
            .settings(Arc::new(preferences.shared()))
            .files(files.clone())
            .build();

        let mut session = Session::new();
        folders::attach_before(&mut session, private);
        let mut app = VectorcraftApp::new(session, services);
        preferences.restore(&mut app);
        if first_run {
            // The desktop workspace stays when a finger touches the screen; Preferences › Devices turns the switch on.
            app.session.prefs.touch_workspace = false;
        }
        // Laying out the numbers that follow the pen takes longer than the rest of a frame, and nobody reads 120 a second.
        app.readout_interval = 0.2;
        let fonts = vectorcraft_ui_egui::configure_ui_fonts(ctx, app.ui_language(), None);
        vectorcraft_ui_egui::panels::properties::install_tool_draft_input(ctx);
        embed::install(ctx, spec, &fonts).map_err(|error| error.to_string())?;
        egui_extras::install_image_loaders(ctx);
        host.clone().install(ctx);
        app.host = Arc::new(host);
        app.adopt_context(ctx);
        folders::attach_after(&mut app, private);

        let loss = GraphicsLoss::default();
        let mut graphics = String::new();
        if let Some(state) = &cc.wgpu_render_state {
            let info = state.adapter.get_info();
            let summary = format!("{} ({:?}, {} {})", info.name, info.backend, info.driver, info.driver_info);
            log::info!("graphics: {summary}");
            app.graphics_adapter = Some(summary);
            graphics = format!("{} {:?}", info.name, info.backend);
            let (loss, ctx) = (loss.clone(), ctx.clone());
            state.set_device_lost_callback(move |reason, message| loss.report(&ctx, format!("{reason:?}: {message}")));
        }

        let pipe = std::env::var_os("CRAFT_INPUT_FIFO").and_then(|path| {
            let ctx = ctx.clone();
            Pipe::open(Path::new(&path), move || ctx.request_repaint()).inspect_err(|error| log::error!("no mouse and pen input: {error}")).ok()
        });
        // After the threads started above, which keep every core. The canvas's renderer starts on the interface's cores, with
        // as many workers whether or not `Cores::tick` has given it the others by then.
        let cores = Cores::claim();
        vectorcraft_render::set_usable_cores(cores.as_ref().map(Cores::count));
        Ok(Self {
            app,
            preferences,
            files,
            pipe,
            input: Input::default(),
            pen,
            last_pen: None,
            loss,
            look: true,
            to_open: Vec::new(),
            lock: ViewportLock::default(),
            bar: Bar::load(private.join("tablet-bar.json")),
            cores,
            graphics,
            last_frame: Instant::now(),
            frame_ms: 0.0,
        })
    }

    /// Hands the canvas what the pen measured, and says what presses.
    fn feed_pen(&mut self, readings: Vec<Option<Pen>>, barrel: Option<bool>, source: Option<Source>) {
        if let Some(down) = barrel {
            self.pen.set_barrel(down);
        }
        for reading in readings {
            match reading {
                Some(pen) => {
                    self.pen.set(Some(sample(pen, pen.pressure)));
                    self.last_pen = Some(pen);
                }
                None => {
                    if let Some(pen) = self.last_pen {
                        self.pen.set(Some(sample(pen, 0.0)));
                    }
                }
            }
        }
        match source {
            Some(Source::Pen) => touch::set_source(touch::Source::Pen),
            Some(other) => {
                // A finger or the mouse draws without the pen's pressure and end.
                self.pen.set(None);
                self.last_pen = None;
                touch::set_source(if other == Source::Mouse { touch::Source::Mouse } else { touch::Source::Finger });
            }
            None => {}
        }
    }

    /// Opens what the picker and other apps handed over.
    fn open_files(&mut self) {
        if self.to_open.is_empty() || self.app.file_dialog_open() || self.app.session.plugins_loading() {
            return;
        }
        for path in std::mem::take(&mut self.to_open) {
            // A file that cannot be opened is reported in the window.
            if let Err(error) = vectorcraft_ui_egui::io::open_reporting(&mut self.app, &path.to_string_lossy()) {
                log::warn!("{}: {error}", path.display());
            }
        }
    }

    /// Android may end the app before it is seen again: keeps the preferences and unsaved work now.
    fn keep_everything(&mut self) {
        self.preferences.flush(&self.app);
        if self.app.session.documents().iter().any(|document| document.is_dirty())
            && let Err(error) = self.app.session.execute("file.recovery.save", &serde_json::json!({}))
        {
            log::warn!("no recovery copies: {error}");
        }
    }

    /// Holds the active document's view to the lock; where it is then.
    fn hold_view(&mut self) -> Option<Placement> {
        let view = self.app.view_mut()?;
        let held = self.lock.hold(Placement { rotation: view.rotation, zoom: view.zoom, center: [view.center.x, view.center.y] });
        (view.rotation, view.zoom, view.center.x, view.center.y) = (held.rotation, held.zoom, held.center[0], held.center[1]);
        Some(held)
    }

    fn count_frame(&mut self) {
        let now = Instant::now();
        let ms = now.duration_since(self.last_frame).as_secs_f32() * 1000.0;
        self.last_frame = now;
        // Nothing is drawn while nothing changes: a long gap is rest, not a slow frame.
        if ms < 250.0 {
            self.frame_ms = if self.frame_ms <= 0.0 { ms } else { self.frame_ms * 0.9 + ms * 0.1 };
        }
    }

    fn show_bar(&mut self, ctx: &egui::Context, view: Option<Placement>) {
        let canvas = self.app.free_canvas_area().unwrap_or_else(|| ctx.content_rect());
        let size = (self.app.session.prefs.ui_scaling * 100.0).round() as u32;
        match self.bar.show(ctx, canvas, &mut self.lock, view, (size, SIZES)) {
            Some(Pressed::Open) => self.files.open_documents(),
            Some(Pressed::Size(percent)) => {
                // The preference itself, which the interface and the canvas both follow.
                self.app.session.prefs.ui_scaling = f64::from(percent) / 100.0;
                ctx.request_repaint();
            }
            None => {}
        }
        if self.bar.fps {
            let perf = &self.app.perf;
            let text = format!(
                "{:.0} FPS | khung {:.1} ms | vẽ {:.1} ms | {}",
                1000.0 / self.frame_ms.max(0.1),
                perf.frame_ms,
                perf.render_ms,
                self.graphics
            );
            self.bar.show_fps(ctx, canvas, text);
        }
    }
}

impl eframe::App for Shell {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let messages = self.pipe.as_mut().map(Pipe::read).unwrap_or_default();
        let tablet = self.input.apply(raw, messages, ctx.pixels_per_point());
        self.look |= tablet.files;
        if tablet.paste {
            // The window's glue holds the text copied here; it sends a paste next frame, also without text.
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::RequestPaste);
        }
        self.feed_pen(tablet.pen, tablet.barrel, tablet.source);
        let leaving = raw.events.iter().any(|event| matches!(event, egui::Event::WindowFocused(false)));
        self.app.raw_input(ctx, raw);
        embed::before_input(ctx, |out| self.app.frame_input(out));
        if leaving {
            self.keep_everything();
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Without the pipe nothing says when an answer has come.
        if std::mem::take(&mut self.look) || self.files.picking() || self.pipe.is_none() {
            self.to_open.extend(self.files.collect());
            if self.files.picking() {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
        self.open_files();
        if !self.to_open.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if let Some(why) = self.loss.take() {
            // eframe cannot give a window a new device: the user saves and starts again.
            let kept = self.app.graphics_lost(&why);
            self.app.status(if kept {
                "The graphics device was lost: unsaved changes are kept for Data Recovery. Save your documents and restart VectorCraft"
            } else {
                "The graphics device was lost: save your documents and restart VectorCraft"
            });
        }
        self.app.tick(ctx);
        embed::logic(ctx, || self.app.close_decision());
        if self.app.ui.status == "quit" {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.count_frame();
        embed::before_ui(ui.ctx(), frame);
        self.hold_view();
        self.app.ui(ui);
        let view = self.hold_view();
        self.show_bar(ui.ctx(), view);
        let now = Instant::now();
        if let Some(cores) = &mut self.cores {
            cores.tick(now);
        }
        if let Some(due) = self.preferences.tick(&mut self.app, now) {
            ui.ctx().request_repaint_after(due.saturating_duration_since(now));
        }
    }

    fn on_exit(&mut self) {
        self.preferences.flush(&self.app);
        self.app.session.cancel_plugin_loads();
    }
}
