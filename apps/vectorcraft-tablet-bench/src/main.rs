//! Times what the Galaxy Tab S8 app does each frame, without a screen: the whole window laid out and tessellated at the
//! tablet's size while a pointer hovers, pans, zooms, draws and drags, the canvas's own rendering by thread count, and
//! commands behind the menus.
//!
//! `vectorcraft-tablet-bench [--only NAME] [--seconds S]`. Each line is one scenario: how many frames ran, and the median,
//! 95th percentile and mean time of a frame in ms. A 120 Hz display leaves 8.3 ms.
//!
//! `trained.profdata.xz` beside the manifest is what the tablet recorded of this program, for the APK's compiler: which code
//! runs, and how often. To record it again, build the packages `vectorcraft-android` and `vectorcraft-tablet-bench` together
//! for Android, this binary only, with the APK's profile, target CPU and `-Cprofile-generate`; run it on the tablet with
//! `--seconds 3` and `LLVM_PROFILE_FILE` set; then `llvm-profdata merge -sparse` and `xz -9e` what it wrote.

#![forbid(unsafe_code)]
#![doc(test(attr(forbid(unsafe_code))))]

use std::sync::Arc;
use std::time::{Duration, Instant};

use craft::host::target::{Caps, ShellInfo};
use craft::ui::InstallSpec;
use craft::ui::shell::embed;
use craft::window::system::SystemWindows;
use craft_geom::{Affine, Point, Rect, shapes};
use egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Vec2, pos2, vec2};
use vectorcraft_color::{Color, Paint};
use vectorcraft_doc::{Appearance, Document, Node};
use vectorcraft_engine::Session;
use vectorcraft_render::{RenderOptions, Renderer};
use vectorcraft_ui_egui::{Services, VectorcraftApp, os_window};

#[cfg(target_os = "android")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The tablet's screen in pixels, and its pixels a point (340 dpi).
const SCREEN: Vec2 = Vec2::new(2560.0, 1600.0);
const DENSITY: f32 = 2.125;
const PAGE: (f64, f64) = (1600.0, 1200.0);

/// Deterministic numbers in 0..1.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 1_000_000) as f64 / 1_000_000.0
    }
}

/// `count` mixed paths, as `vectorcraft-cli perf` makes them.
fn drawing(count: usize) -> Result<Document, String> {
    let mut document = Document::new(PAGE.0, PAGE.1);
    let layer = document.layers.first().map(|layer| layer.id);
    let mut numbers = Numbers(42);
    for i in 0..count {
        let (x, y, size) = (numbers.next() * PAGE.0, numbers.next() * PAGE.1, 3.0 + numbers.next() * 22.0);
        let paint = Paint::solid(Color::rgb(numbers.next() as f32, numbers.next() as f32, numbers.next() as f32));
        let id = document.alloc_id();
        let (path, look) = match i % 3 {
            0 => {
                let round = shapes::ellipse(Rect::from_center_size(Point::new(x, y), (2.0 * size, 2.0 * size)));
                (round, Appearance::basic(paint, Paint::solid(Color::BLACK), 0.5))
            }
            1 => (shapes::rectangle(Rect::new(x, y, x + 2.0 * size, y + size)), Appearance::basic(paint, Paint::None, 0.0)),
            _ => (shapes::star(Point::new(x, y), size, size / 2.0, 5, 0.0), Appearance::basic(Paint::None, paint, 2.0)),
        };
        let mut node = Node::path(id, path, look);
        if i % 3 == 1 {
            node.opacity = 0.8;
        }
        document.insert(layer, usize::MAX, node).map_err(|error| error.to_string())?;
    }
    Ok(document)
}

/// The app in a window of the tablet's size, and the clock its frames see.
struct Window {
    app: VectorcraftApp,
    ctx: egui::Context,
    time: f64,
}

impl Window {
    fn open(document: Option<Document>) -> Result<Self, String> {
        let ctx = egui::Context::default();
        let mut services = Services::default();
        let shell = ShellInfo::current();
        let caps = shell.caps.difference(Caps::VIEWPORTS | Caps::WINDOW_COMMANDS | Caps::SCREEN_CAPTURE);
        let spec = InstallSpec::new(shell.caps(caps), Arc::new(SystemWindows)).app_id(os_window::app_id());
        let spec = vectorcraft_ui_egui::stylus::share_pen(spec, &mut services, None);
        let mut session = Session::new();
        if let Some(document) = document {
            session.add_document(document, None);
        }
        let mut app = VectorcraftApp::new(session, services);
        app.session.prefs.touch_workspace = false;
        app.readout_interval = 0.2;
        let fonts = vectorcraft_ui_egui::configure_ui_fonts(&ctx, app.ui_language(), None);
        vectorcraft_ui_egui::panels::properties::install_tool_draft_input(&ctx);
        embed::install(&ctx, spec, &fonts).map_err(|error| error.to_string())?;
        egui_extras::install_image_loaders(&ctx);
        app.adopt_context(&ctx);
        let mut window = Self { app, ctx, time: 0.0 };
        // Fonts, icons and the first layout.
        window.rest(Duration::from_millis(1500));
        Ok(window)
    }

    /// One frame of the shell (`apps/vectorcraft-android/src/shell.rs`) with `events`, tessellated as the window draws it.
    fn frame(&mut self, events: Vec<Event>) -> Duration {
        self.time += 1.0 / 120.0;
        let mut raw = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, SCREEN / DENSITY)),
            time: Some(self.time),
            max_texture_side: Some(8192),
            focused: true,
            events,
            ..RawInput::default()
        };
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(DENSITY);
        let start = Instant::now();
        let Self { app, ctx, .. } = self;
        app.raw_input(ctx, &mut raw);
        embed::before_input(ctx, |out| app.frame_input(out));
        let mut out = ctx.run_ui(raw, |ui| {
            app.tick(ui.ctx());
            embed::logic(ui.ctx(), || app.close_decision());
            app.ui(ui);
        });
        out.textures_delta.clear();
        let drawn = ctx.tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point);
        let spent = start.elapsed();
        std::hint::black_box(drawn);
        spent
    }

    /// Frames without input for `time`, for the work of other threads to arrive.
    fn rest(&mut self, time: Duration) {
        let start = Instant::now();
        while start.elapsed() < time {
            self.frame(vec![]);
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    /// The middle of the canvas, or of the window without a document.
    fn middle(&self) -> Pos2 {
        let canvas = self.app.view().map(|view| view.rect).filter(|rect| rect.is_positive());
        canvas.map_or((SCREEN / DENSITY / 2.0).to_pos2(), |rect| rect.center())
    }
}

/// The time of each frame of a scenario.
fn report(name: &str, mut frames: Vec<f64>, note: &str) {
    frames.sort_by(f64::total_cmp);
    let at = |share: f64| frames.get(((frames.len() as f64 * share) as usize).min(frames.len().saturating_sub(1))).copied().unwrap_or(0.0);
    let mean = frames.iter().sum::<f64>() / frames.len().max(1) as f64;
    println!("{name:<22} {:>6} frames  median {:>8.3}  p95 {:>8.3}  mean {mean:>8.3} ms  {note}", frames.len(), at(0.5), at(0.95));
}

/// A circle around `middle`: where the pointer is at step `i`.
fn around(middle: Pos2, i: usize, radius: f32) -> Pos2 {
    let angle = i as f32 * 0.07;
    middle + vec2(angle.cos(), angle.sin()) * radius * (0.6 + 0.4 * (angle * 0.31).sin())
}

fn press(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
}

type Input = fn(usize, Pos2) -> Vec<Event>;

/// What the pointer does in each scenario, by the frame's number and the middle of the canvas.
const SCENARIOS: [(&str, &str, Input); 6] = [
    ("still", "selection", |_, _| vec![]),
    ("hover", "selection", |i, middle| vec![Event::PointerMoved(around(middle, i, 160.0))]),
    ("hover-panels", "selection", |i, _| {
        let size = SCREEN / DENSITY;
        vec![Event::PointerMoved(pos2(size.x - 40.0 - (i % 200) as f32, 60.0 + (i * 3 % 600) as f32))]
    }),
    ("pan", "selection", |i, middle| {
        let step = around(Pos2::ZERO, i, 14.0).to_vec2();
        vec![
            Event::PointerMoved(middle),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: step,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: Modifiers::NONE,
            },
        ]
    }),
    ("zoom", "selection", |i, middle| vec![Event::PointerMoved(middle), Event::Zoom(if i % 60 < 30 { 1.02 } else { 1.0 / 1.02 })]),
    ("draw", "pencil", |i, middle| {
        let at = around(middle, i, 140.0);
        // A stroke of 60 frames, then a new one.
        match i % 60 {
            0 => vec![Event::PointerMoved(at), press(at, true)],
            59 => vec![Event::PointerMoved(at), press(at, false)],
            _ => vec![Event::PointerMoved(at)],
        }
    }),
];

fn scenarios(document: &str, count: Option<usize>, only: Option<&str>, seconds: f64) -> Result<(), String> {
    let names: Vec<_> = SCENARIOS.iter().map(|scenario| (format!("{document}/{}", scenario.0), scenario)).collect();
    let wanted = |name: &str| only.is_none_or(|only| name.contains(only));
    if !names.iter().any(|(name, _)| wanted(name)) {
        return Ok(());
    }
    let start = Instant::now();
    let mut window = Window::open(count.map(drawing).transpose()?)?;
    println!("{document}: opened in {:.0} ms", start.elapsed().as_secs_f64() * 1000.0 - 1500.0);
    for (name, (_, tool, input)) in &names {
        // Only a document has a view to pan, zoom and draw in.
        if !wanted(name) || (count.is_none() && !matches!(name.rsplit('/').next(), Some("still" | "hover" | "hover-panels"))) {
            continue;
        }
        if count.is_some() {
            window.app.select_tool(tool);
        }
        window.rest(Duration::from_millis(300));
        let middle = window.middle();
        let (start, mut frames, mut i) = (Instant::now(), vec![], 0);
        // The canvas's own renders, by the time each took.
        let (mut renders, mut last) = (vec![], window.app.perf.render_ms);
        while start.elapsed().as_secs_f64() < seconds || i % 60 != 0 {
            let spent = window.frame(input(i, middle));
            frames.push(spent.as_secs_f64() * 1000.0);
            if window.app.perf.render_ms != last {
                last = window.app.perf.render_ms;
                renders.push(last);
            }
            i += 1;
            // The display's pace: a frame that ends early waits for the next refresh, as the canvas's thread renders on.
            std::thread::sleep(Duration::from_secs_f64(1.0 / 120.0).saturating_sub(spent));
        }
        let mean = renders.iter().sum::<f64>() / renders.len().max(1) as f64;
        report(name, frames, &format!("canvas: {} renders, mean {mean:.2} ms", renders.len()));
    }
    Ok(())
}

/// The canvas of `count` paths rendered whole at the tablet's size, by the number of threads.
fn canvas_by_threads(count: usize, only: Option<&str>, seconds: f64) -> Result<(), String> {
    let name = format!("canvas/{count}");
    if only.is_some_and(|only| !name.contains(only)) {
        return Ok(());
    }
    let document = drawing(count)?;
    let (w, h) = (1900, 1400);
    let view = Affine::scale(f64::from(w) / PAGE.0);
    let options = RenderOptions::default();
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get) as u16;
    for threads in 0..=cores {
        let mut renderer = Renderer::new();
        renderer.threads = threads;
        let mut frames = vec![];
        std::hint::black_box(renderer.render_words(&document, w, h, view, &options));
        let start = Instant::now();
        while start.elapsed().as_secs_f64() < seconds / 2.0 || frames.len() < 5 {
            let start = Instant::now();
            std::hint::black_box(renderer.render_words(&document, w, h, view, &options));
            frames.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        report(&format!("{name} x{threads}"), frames, "");
    }
    Ok(())
}

/// Commands of everyday work, one after the other on the light drawing. They also show a compiler that is trained with this
/// program (`-Cprofile-generate`) that their code runs.
const COMMANDS: [(&str, &str); 25] = [
    ("text.create", r#"{"x": 100, "y": 100, "text": "VectorCraft Tab S8: đường nét, chữ và màu", "size": 40}"#),
    ("type.createOutlines", "{}"),
    ("edit.undo", "{}"),
    ("select.all", "{}"),
    ("edit.copy", "{}"),
    ("edit.paste", "{}"),
    ("edit.undo", "{}"),
    ("select.all", "{}"),
    ("object.group", "{}"),
    ("edit.undo", "{}"),
    ("paint.setFill", r##"{"color": "#3366cc"}"##),
    ("stroke.set", r#"{"weight": 3}"#),
    ("edit.undo", "{}"),
    ("edit.undo", "{}"),
    ("object.pathfinder.unite", "{}"),
    ("edit.undo", "{}"),
    ("select.all", "{}"),
    ("effect.expandAppearance", "{}"),
    ("edit.undo", "{}"),
    ("document.serialize", r#"{"format": "svg"}"#),
    ("document.serialize", r#"{"format": "pdf"}"#),
    ("select.all", "{}"),
    ("edit.clear", "{}"),
    ("edit.undo", "{}"),
    ("edit.undo", "{}"),
];

fn commands(only: Option<&str>, seconds: f64) -> Result<(), String> {
    if only.is_some_and(|only| !"commands".contains(only)) {
        return Ok(());
    }
    let mut session = Session::new();
    session.add_document(drawing(300)?, None);
    let mut spent = vec![(vec![], String::new()); COMMANDS.len()];
    let start = Instant::now();
    while start.elapsed().as_secs_f64() < seconds {
        for ((id, params), (spent, note)) in COMMANDS.iter().zip(&mut spent) {
            let params = serde_json::from_str(params).map_err(|error| format!("{id}: {error}"))?;
            let start = Instant::now();
            if let Err(error) = std::hint::black_box(session.execute(id, &params)) {
                *note = format!("refused: {error}");
            }
            spent.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    for ((id, _), (spent, note)) in COMMANDS.iter().zip(spent) {
        report(id, spent, &note);
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let (mut only, mut seconds) = (None, 2.0);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--only" => only = Some(value()?),
            "--seconds" => seconds = value()?.parse().map_err(|error| format!("--seconds: {error}"))?,
            other => return Err(format!("unknown option {other}")),
        }
    }
    let only = only.as_deref();
    scenarios("home", None, only, seconds)?;
    scenarios("light", Some(300), only, seconds)?;
    scenarios("heavy", Some(20_000), only, seconds)?;
    canvas_by_threads(300, only, seconds)?;
    canvas_by_threads(20_000, only, seconds)?;
    commands(only, seconds)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vectorcraft-tablet-bench: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
