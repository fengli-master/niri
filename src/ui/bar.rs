//! Built-in status bar: window dots, clock, volume, Wi-Fi and battery.
//!
//! The bar belongs to the workspace: every visible workspace draws its own bar at its top edge,
//! above its windows, with the dots of its own windows. So it moves with the workspace during a
//! workspace switch and shows up scaled down inside the overview thumbnails. It reserves its height
//! at the top of the working area, see [`reserved_height()`].

use std::cell::RefCell;
use std::ffi::CStr;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use calloop::channel::{Channel, Sender};
use niri_config::{Color, Config};
use ordered_float::NotNan;
use pangocairo::cairo::{self, ImageSurface};
use pangocairo::pango::{self, FontDescription};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::output::Output;
use smithay::reexports::gbm::Format as Fourcc;
use smithay::utils::{Point, Transform};

use crate::animation::{Animation, Clock};
use crate::render_helpers::primary_gpu_texture::PrimaryGpuTextureRenderElement;
use crate::render_helpers::renderer::NiriRenderer;
use crate::render_helpers::texture::{TextureBuffer, TextureRenderElement};
use crate::utils::{output_size, to_physical_precise_round};

/// How long a slide-out waits for the windows to start moving before going ahead anyway.
const HIDE_WAIT: Duration = Duration::from_millis(150);

/// Logical padding at the left and right edges of the bar.
const PADDING: i32 = 12;

/// How long a rendered texture is kept after its last use.
const TEXTURE_LIFETIME: Duration = Duration::from_secs(1);

/// Height currently reserved at the top of every output, in logical pixels.
///
/// The layout reads this when computing the working area. It's a global because the bar is the
/// same on every output and the layout has no other way to learn about it.
static RESERVED_HEIGHT: AtomicU32 = AtomicU32::new(0);

/// Height that the bar takes away from the top of the working area, in logical pixels.
pub fn reserved_height() -> f64 {
    f64::from(RESERVED_HEIGHT.load(Ordering::Relaxed))
}

/// State of one window on the workspace, drawn as a dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dot {
    Normal,
    Active,
    Urgent,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    clock: String,
    volume: Option<Volume>,
    wifi: Option<Wifi>,
    battery: Option<Battery>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Volume {
    percent: u32,
    muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wifi {
    Offline,
    /// Connected, with the signal strength in percent if known.
    Connected(Option<u32>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Battery {
    percent: u32,
    charging: bool,
    plugged: bool,
}

/// Everything that the rendered texture depends on.
#[derive(Debug, Clone, PartialEq)]
struct RenderKey {
    scale: NotNan<f64>,
    width: i32,
    config: niri_config::Bar,
    dots: Vec<Dot>,
    status: Status,
}

/// A rendered bar. Workspaces with the same dots on same-sized outputs share one.
struct CachedTexture {
    key: RenderKey,
    buffer: Option<TextureBuffer<GlesTexture>>,
    last_used: Duration,
}

pub struct Bar {
    /// Whether the user wants the bar shown; toggled by the `toggle-bar` action.
    shown: bool,
    /// Slide animation of the shown fraction, from 0 (hidden) to 1.
    anim: Option<Animation>,
    /// Shown fraction when no animation is running.
    rest_fraction: f64,
    /// Set while a slide-out waits for the windows to start moving; the wait ends at this time.
    hide_deadline: Option<Duration>,
    status: Status,
    textures: RefCell<Vec<CachedTexture>>,
    /// Tells the status thread whether anybody is looking; it skips the costlier polls if not.
    visible: Arc<AtomicBool>,
    clock: Clock,
    config: Rc<RefCell<Config>>,
}

impl Bar {
    /// Creates the bar and the channel that delivers status updates from its polling thread.
    pub fn new(clock: Clock, config: Rc<RefCell<Config>>) -> (Self, Channel<Status>) {
        let (tx, rx) = calloop::channel::channel();
        let visible = Arc::new(AtomicBool::new(false));

        let thread_visible = visible.clone();
        let res = thread::Builder::new()
            .name("Bar Status".to_owned())
            .spawn(move || poll_status(tx, thread_visible));
        if let Err(err) = res {
            warn!("error spawning the bar status thread: {err:?}");
        }

        let shown = !config.borrow().bar.hide_at_startup;
        let bar = Self {
            shown,
            anim: None,
            rest_fraction: if shown { 1. } else { 0. },
            hide_deadline: None,
            status: Status::default(),
            textures: RefCell::new(Vec::new()),
            visible,
            clock,
            config,
        };
        bar.sync_reserved_height();

        (bar, rx)
    }

    fn target_height(&self) -> u32 {
        let config = &self.config.borrow().bar;
        if self.shown && !config.off {
            u32::from(config.height)
        } else {
            0
        }
    }

    /// Updates the reserved height; returns whether it changed.
    ///
    /// The space is reserved or released right away rather than following the slide, so that
    /// windows resize once and animate on their own.
    pub fn sync_reserved_height(&self) -> bool {
        let target = self.target_height();
        self.visible.store(target != 0, Ordering::Relaxed);
        RESERVED_HEIGHT.swap(target, Ordering::Relaxed) != target
    }

    pub fn toggle(&mut self) {
        self.shown = !self.shown;
        self.sync_reserved_height();

        if self.shown {
            // Slide in right away: the bar covers the windows until they move out of the way.
            self.hide_deadline = None;
            self.slide_to(1.);
        } else {
            // Sliding out right away would uncover the wallpaper above the windows, which start
            // moving only once they commit their new size. Wait for them, see
            // `advance_pending_hide()`.
            self.hide_deadline = Some(self.clock.now_unadjusted() + HIDE_WAIT);
        }
    }

    fn slide_to(&mut self, to: f64) {
        let from = self.shown_fraction();
        self.rest_fraction = to;

        // Use the window resize animation so that the bar moves in step with the windows.
        let anim = self.config.borrow().animations.window_resize.anim;
        self.anim = Some(Animation::new(self.clock.clone(), from, to, 0., anim));
    }

    /// Whether the bar is about to slide out and is waiting for the windows to start moving.
    pub fn is_waiting_to_hide(&self) -> bool {
        self.hide_deadline.is_some()
    }

    /// Starts the pending slide-out if `windows_ready`, or if they took too long.
    pub fn advance_pending_hide(&mut self, windows_ready: bool) {
        let Some(deadline) = self.hide_deadline else {
            return;
        };

        if windows_ready || self.clock.now_unadjusted() >= deadline {
            self.hide_deadline = None;
            self.slide_to(0.);
        }
    }

    pub fn set_status(&mut self, status: Status) {
        self.status = status;
    }

    fn shown_fraction(&self) -> f64 {
        match &self.anim {
            Some(anim) => anim.clamped_value().clamp(0., 1.),
            None => self.rest_fraction,
        }
    }

    pub fn advance_animations(&mut self) {
        if self.anim.as_ref().is_some_and(|anim| anim.is_done()) {
            self.anim = None;
        }
    }

    pub fn are_animations_ongoing(&self) -> bool {
        self.anim.is_some() || self.hide_deadline.is_some()
    }

    /// Renders the bar of one workspace, positioned relative to the top left of that workspace.
    pub fn render<R: NiriRenderer>(
        &self,
        renderer: &mut R,
        output: &Output,
        dots: Vec<Dot>,
    ) -> Option<PrimaryGpuTextureRenderElement> {
        let config = self.config.borrow();
        let config = &config.bar;
        if config.off {
            return None;
        }

        let fraction = self.shown_fraction();
        if fraction == 0. {
            return None;
        }

        let scale = output.current_scale().fractional_scale();
        let width = to_physical_precise_round(scale, output_size(output).w);
        let key = RenderKey {
            scale: NotNan::new(scale).unwrap(),
            width,
            config: config.clone(),
            dots,
            status: self.status.clone(),
        };

        let now = self.clock.now_unadjusted();
        let mut textures = self.textures.borrow_mut();
        let buffer = match textures.iter_mut().find(|texture| texture.key == key) {
            Some(texture) => {
                texture.last_used = now;
                texture.buffer.clone()
            }
            None => {
                // Whatever the new texture replaces has gone unused by now.
                textures.retain(|texture| now.saturating_sub(texture.last_used) < TEXTURE_LIFETIME);

                let buffer = render(renderer.as_gles_renderer(), &key).ok();
                textures.push(CachedTexture {
                    key,
                    buffer: buffer.clone(),
                    last_used: now,
                });
                buffer
            }
        };
        let buffer = buffer?;

        let y = -f64::from(config.height) * (1. - fraction);
        let location = Point::from((0., y));
        let location = location.to_physical_precise_round(scale).to_logical(scale);

        let elem = TextureRenderElement::from_texture_buffer(
            buffer,
            location,
            1.,
            None,
            None,
            Kind::Unspecified,
        );
        Some(PrimaryGpuTextureRenderElement(elem))
    }
}

fn hex(color: Color) -> String {
    let [r, g, b, _] = color.to_array_unpremul();
    let byte = |x: f32| (x.clamp(0., 1.) * 255.).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b))
}

fn span(buf: &mut String, color: Color, text: &str) {
    let text = pango::glib::markup_escape_text(text);
    write!(buf, "<span foreground='{}'>{text}</span>", hex(color)).unwrap();
}

fn dots_markup(config: &niri_config::Bar, dots: &[Dot]) -> String {
    let mut buf = String::new();
    for (idx, dot) in dots.iter().enumerate() {
        if idx > 0 {
            buf.push(' ');
        }
        match dot {
            Dot::Normal => span(&mut buf, config.muted_color, "○"),
            Dot::Active => span(&mut buf, config.accent_color, "●"),
            Dot::Urgent => span(&mut buf, config.urgent_color, "●"),
        }
    }
    buf
}

/// Volume, Wi-Fi and battery, with Nerd Font icons.
fn status_markup(config: &niri_config::Bar, status: &Status) -> String {
    let mut segments = Vec::new();

    if let Some(volume) = status.volume {
        let mut buf = String::new();
        if volume.muted {
            span(&mut buf, config.muted_color, "\u{eee8} muted");
        } else {
            let icon = match volume.percent {
                0..=33 => "\u{f026}",
                34..=66 => "\u{f027} ",
                _ => "\u{f028} ",
            };
            let text = format!("{icon} {}%", volume.percent);
            span(&mut buf, config.text_color, &text);
        }
        segments.push(buf);
    }

    if let Some(wifi) = status.wifi {
        let mut buf = String::new();
        match wifi {
            Wifi::Offline => span(&mut buf, config.muted_color, "\u{f071} offline"),
            Wifi::Connected(Some(percent)) => {
                let text = format!("\u{f1eb}  {percent}%");
                span(&mut buf, config.text_color, &text);
            }
            Wifi::Connected(None) => span(&mut buf, config.text_color, "\u{f1eb} "),
        }
        segments.push(buf);
    }

    if let Some(battery) = status.battery {
        let icon = if battery.charging || battery.plugged {
            "\u{f0e7}"
        } else {
            match battery.percent {
                0..=19 => "\u{f244} ",
                20..=39 => "\u{f243} ",
                40..=59 => "\u{f242} ",
                60..=79 => "\u{f241} ",
                _ => "\u{f240} ",
            }
        };
        let color = if battery.percent <= 10 && !battery.charging {
            config.urgent_color
        } else if battery.percent <= 25 {
            config.warning_color
        } else {
            config.text_color
        };

        let mut buf = String::new();
        let text = format!("{icon} {}%", battery.percent);
        span(&mut buf, color, &text);
        segments.push(buf);
    }

    segments.join("  ")
}

fn render(
    renderer: &mut GlesRenderer,
    key: &RenderKey,
) -> anyhow::Result<TextureBuffer<GlesTexture>> {
    let _span = tracy_client::span!("bar::render");

    let scale = key.scale.into_inner();
    let config = &key.config;
    let width = key.width.max(1);
    let height: i32 = to_physical_precise_round(scale, f64::from(config.height));
    let height = height.max(1);
    let padding: i32 = to_physical_precise_round(scale, PADDING);

    let mut font = FontDescription::from_string(&config.font);
    font.set_absolute_size(to_physical_precise_round(scale, font.size()));

    let surface = ImageSurface::create(cairo::Format::ARgb32, width, height)?;
    let cr = cairo::Context::new(&surface)?;

    let [r, g, b, _] = config.background_color.to_array_unpremul();
    cr.set_source_rgb(r.into(), g.into(), b.into());
    cr.paint()?;

    let [r, g, b, _] = config.text_color.to_array_unpremul();
    cr.set_source_rgb(r.into(), g.into(), b.into());

    // Draws one piece of markup, vertically centered, at the X position that `x` computes from
    // the piece's width.
    let draw = |markup: &str, x: &dyn Fn(i32) -> i32| {
        let layout = pangocairo::functions::create_layout(&cr);
        layout.context().set_round_glyph_positions(false);
        layout.set_font_description(Some(&font));
        layout.set_markup(markup);

        let (text_width, text_height) = layout.pixel_size();
        cr.move_to(x(text_width).into(), f64::from(height - text_height) / 2.);
        pangocairo::functions::show_layout(&cr, &layout);
    };

    draw(&dots_markup(config, &key.dots), &|_| padding);
    let clock = pango::glib::markup_escape_text(&key.status.clock);
    draw(&clock, &|text_width| (width - text_width) / 2);
    draw(&status_markup(config, &key.status), &|text_width| {
        width - padding - text_width
    });

    drop(cr);

    let data = surface.take_data().unwrap();
    let buffer = TextureBuffer::from_memory(
        renderer,
        &data,
        Fourcc::Argb8888,
        (width, height),
        false,
        scale,
        Transform::Normal,
        Vec::new(),
    )?;

    Ok(buffer)
}

/// Polls the status once a second and sends it over whenever it changes.
///
/// The clock and the battery are cheap to read and always kept fresh. Volume and Wi-Fi run a
/// command each, so they are polled only while the bar is visible.
fn poll_status(tx: Sender<Status>, visible: Arc<AtomicBool>) {
    let mut status = Status::default();
    let mut tick = 0u32;

    loop {
        let mut new = status.clone();
        new.clock = read_clock();
        new.battery = read_battery();

        if visible.load(Ordering::Relaxed) {
            new.volume = read_volume();
            if tick % 5 == 0 {
                new.wifi = read_wifi();
            }
            tick = tick.wrapping_add(1);
        } else {
            // Refresh Wi-Fi right away once the bar is visible again.
            tick = 0;
        }

        if new != status {
            status = new.clone();
            if tx.send(new).is_err() {
                // The compositor is shutting down.
                break;
            }
        }

        thread::sleep(Duration::from_secs(1));
    }
}

fn read_clock() -> String {
    let mut buf = [0u8; 64];
    let format = c"%a %b %d  %H:%M";

    // SAFETY: localtime_r() and strftime() write only into the buffers we pass, which are valid
    // for the given sizes; strftime() NUL-terminates when it returns nonzero.
    let len = unsafe {
        let time = libc::time(std::ptr::null_mut());
        let mut tm = std::mem::zeroed::<libc::tm>();
        if libc::localtime_r(&time, &mut tm).is_null() {
            return String::new();
        }
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr(), &tm)
    };
    if len == 0 {
        return String::new();
    }

    CStr::from_bytes_until_nul(&buf)
        .map(|text| text.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|x| x.trim().to_owned())
}

fn read_battery() -> Option<Battery> {
    let mut battery = None;
    let mut plugged = false;

    for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let path = entry.path();
        match read_trimmed(path.join("type")).as_deref() {
            Some("Mains") => plugged |= read_trimmed(path.join("online")).as_deref() == Some("1"),
            // Skip batteries of peripherals such as mice.
            Some("Battery") if read_trimmed(path.join("scope")).as_deref() != Some("Device") => {
                let percent = read_trimmed(path.join("capacity")).and_then(|x| x.parse().ok());
                let state = read_trimmed(path.join("status"));
                if let (Some(percent), None) = (percent, battery) {
                    battery = Some((percent, state.as_deref() == Some("Charging")));
                }
            }
            _ => (),
        }
    }

    let (percent, charging) = battery?;
    Some(Battery {
        percent,
        charging,
        plugged,
    })
}

fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output.status.success().then_some(())?;
    String::from_utf8(output.stdout).ok()
}

/// Reads the default audio sink volume from WirePlumber, e.g. `Volume: 0.75 [MUTED]`.
fn read_volume() -> Option<Volume> {
    let output = command_output("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
    let mut words = output.split_whitespace().skip(1);
    let volume: f64 = words.next()?.parse().ok()?;
    Some(Volume {
        percent: (volume * 100.).round() as u32,
        muted: words.next() == Some("[MUTED]"),
    })
}

/// Removes ANSI escape sequences such as colors.
fn strip_escapes(text: &str) -> String {
    let mut rv = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            rv.push(c);
            continue;
        }
        // Skip until the letter that ends the sequence.
        for c in chars.by_ref() {
            if c.is_ascii_alphabetic() {
                break;
            }
        }
    }
    rv
}

fn read_wifi() -> Option<Wifi> {
    // The first wireless interface.
    let interface = fs::read_dir("/sys/class/net")
        .ok()?
        .flatten()
        .find(|entry| entry.path().join("wireless").exists())?
        .file_name();
    let interface = interface.to_str()?;

    let state = read_trimmed(format!("/sys/class/net/{interface}/operstate"));
    if state.as_deref() != Some("up") {
        return Some(Wifi::Offline);
    }

    // The signal strength comes from iwd, if that's what manages the interface.
    let rssi = command_output("iwctl", &["station", interface, "show"]).and_then(|output| {
        // The output is a table of "RSSI   -51 dBm" rows that may carry color escapes.
        let output = strip_escapes(&output);
        output.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("RSSI")).then_some(())?;
            words.next()?.parse::<f64>().ok()
        })
    });

    // -90 dBm is 0%, -45 dBm and better is 100%.
    let percent = rssi.map(|rssi| ((rssi + 90.) / 45. * 100.).round().clamp(0., 100.) as u32);
    Some(Wifi::Connected(percent))
}
