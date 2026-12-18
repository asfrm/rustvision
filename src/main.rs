#![windows_subsystem = "windows"]

use eframe::egui;
use std::collections::HashMap;
use std::ptr::null_mut;
use winapi::shared::minwindef::DWORD;
use winapi::um::handleapi::CloseHandle;
use winapi::um::processthreadsapi::OpenProcess;
use winapi::um::psapi::GetProcessImageFileNameW;
use winapi::um::wingdi::{
    CreateDCW, DeleteDC, GetDeviceGammaRamp, SetDeviceGammaRamp, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE,
};
use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;
use winapi::um::winuser::{
    EnumDisplayDevicesW, GetAsyncKeyState, GetForegroundWindow, GetWindowThreadProcessId,
};

type GammaRamp = [u16; 768];
const FADE_STEPS: f32 = 40.0;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct MonitorInfo {
    name: String,
    label: String,
}

#[derive(Clone, Copy, PartialEq)]
struct DisplaySettings {
    gamma: f32,
    brightness_pct: f32,
    contrast_pct: f32,
}

impl DisplaySettings {
    fn gamma_from_adj(adj: f32) -> f32 {
        (1.0 + adj).max(0.01)
    }
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            gamma: 1.0,
            brightness_pct: 50.0,
            contrast_pct: 50.0,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum KeyTarget {
    Toggle,
    Auto,
}

#[derive(PartialEq)]
enum Lang {
    En,
    Ru,
}

struct I18n;

impl I18n {
    fn tr<'a>(lang: &'a Lang, key: &'a str) -> &'a str {
        match (lang, key) {
            (Lang::En, "autoMode") => "Auto mode",
            (Lang::Ru, "autoMode") => "Авто-режим",
            (Lang::En, "bind") => "Bind:",
            (Lang::Ru, "bind") => "Бинд:",
            (Lang::En, "process") => "Process:",
            (Lang::Ru, "process") => "Процесс:",
            (Lang::En, "toggleBind") => "Toggle bind:",
            (Lang::Ru, "toggleBind") => "Бинд вкл/выкл:",
            (Lang::En, "monitors") => "Monitors:",
            (Lang::Ru, "monitors") => "Мониторы:",
            (Lang::En, "gamma") => "Gamma",
            (Lang::Ru, "gamma") => "Гамма",
            (Lang::En, "brightness") => "Brightness",
            (Lang::Ru, "brightness") => "Яркость",
            (Lang::En, "contrast") => "Contrast",
            (Lang::Ru, "contrast") => "Контрастность",
            (Lang::En, "reset") => "Reset",
            (Lang::Ru, "reset") => "Сброс",
            (Lang::En, "waiting") => "Waiting..",
            (Lang::Ru, "waiting") => "Жду..",
            (Lang::En, "active") => "Active..",
            (Lang::Ru, "active") => "Работаю..",
            (Lang::En, "listening") => "...",
            (Lang::Ru, "listening") => "...",
            (Lang::En, "monitorAll") => "All",
            (Lang::Ru, "monitorAll") => "Все",
            _ => key,
        }
    }
}

fn preference() -> Option<std::path::PathBuf> {
    Some(
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("RustVision")
            .join("close-to-tray"),
    )
}

fn make_tray() -> Result<tray_icon::TrayIcon, Box<dyn std::error::Error>> {
    use tray_icon::{
        menu::{Menu, MenuItem},
        Icon, TrayIconBuilder,
    };
    let menu = Menu::new();
    menu.append(&MenuItem::with_id("open", "Open RustVision", true, None))?;
    menu.append(&MenuItem::with_id("exit", "Exit", true, None))?;
    let image = load_icon().ok_or("Missing icon")?;
    Ok(TrayIconBuilder::new()
        .with_tooltip("RustVision")
        .with_menu(Box::new(menu))
        .with_icon(Icon::from_rgba(image.rgba, image.width, image.height)?)
        .build()?)
}

struct Device {
    original: GammaRamp,
    current: GammaRamp,
    from: GammaRamp,
    target: Option<GammaRamp>,
    progress: f32,
    restore_failed: bool,
}
impl Device {
    fn new(original: GammaRamp) -> Self {
        Self {
            original,
            current: original,
            from: original,
            target: None,
            progress: 1.0,
            restore_failed: false,
        }
    }
    fn transition(&mut self, target: Option<GammaRamp>) {
        self.restore_failed = false;
        self.from = self.current;
        self.target = target;
        self.progress = 0.0;
    }
    fn advance(&mut self, write: impl FnOnce(&GammaRamp) -> bool) -> bool {
        if self.progress >= 1.0 {
            return true;
        }
        let progress = (self.progress + 1.0 / FADE_STEPS).min(1.0);
        let target = self.target.as_ref().unwrap_or(&self.original);
        let next = if progress >= 1.0 {
            *target
        } else {
            lerp_ramp(&self.from, target, progress)
        };
        if !write(&next) {
            return false;
        }
        self.progress = progress;
        self.current = next;
        true
    }
}

fn gamma(name: &str, value: Option<&GammaRamp>) -> Option<GammaRamp> {
    let wide = to_wide(name);
    let mut buffer = value.copied().unwrap_or([0; 768]);
    unsafe {
        let dc = CreateDCW(null_mut(), wide.as_ptr(), null_mut(), null_mut());
        if dc.is_null() {
            return None;
        }
        let ptr = buffer.as_mut_ptr().cast();
        let ok = if value.is_some() {
            SetDeviceGammaRamp(dc, ptr)
        } else {
            GetDeviceGammaRamp(dc, ptr)
        };
        DeleteDC(dc);
        (ok != 0).then_some(buffer)
    }
}

impl AppState {
    fn restore(&mut self) {
        for (name, d) in &self.ramps {
            if gamma(name, Some(&d.original)).is_none() {
                eprintln!("Cannot restore {name}");
            }
        }
    }
}

struct AppState {
    settings: DisplaySettings,
    is_active: bool,
    ramps: HashMap<String, Device>,
    cached_ramp: GammaRamp,
    failed: bool,
    tray_available: bool,
    close_to_tray: bool,
    save_failed: bool,
    quitting: bool,
    hidden: bool,

    start: std::time::Instant,
    monitors: Vec<MonitorInfo>,
    selected_monitors: Vec<bool>,
    select_all: bool,
    toggle_key: i32,
    auto_key: i32,
    waiting_for_key: Option<KeyTarget>,
    last_toggle_state: bool,
    last_auto_state: bool,
    auto_mode: bool,
    target_process: String,
    last_check: f64,
    lang: Lang,
}

impl Default for AppState {
    fn default() -> Self {
        let settings = DisplaySettings::default();
        let mut me = Self {
            settings,
            is_active: false,
            ramps: HashMap::new(),
            cached_ramp: calculate_ramp(&settings),
            failed: false,
            tray_available: false,
            close_to_tray: preference()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .as_deref()
                != Some("false"),
            save_failed: false,
            quitting: false,
            hidden: false,
            start: std::time::Instant::now(),
            monitors: Vec::new(),
            selected_monitors: Vec::new(),
            select_all: true,
            toggle_key: 0x78,
            auto_key: 0x79,
            waiting_for_key: None,
            last_toggle_state: false,
            last_auto_state: false,
            auto_mode: false,
            target_process: "RustClient.exe".to_string(),
            last_check: 0.0,
            lang: Lang::En,
        };
        me.enumerate_monitors();
        me
    }
}

fn calculate_ramp(settings: &DisplaySettings) -> GammaRamp {
    let mut ramp: GammaRamp = [0; 768];
    let brightness = settings.brightness_pct / 100.0;
    let contrast = settings.contrast_pct / 100.0;
    let contrast_factor = (contrast + 0.5).powf(2.0);

    for i in 0..256 {
        let mut val = (i as f32 / 255.0 - 0.5) * contrast_factor + 0.5;
        val += brightness - 0.5;

        if val > 0.0 {
            val = val.powf(1.0 / settings.gamma.max(0.01));
        }

        let word = (val.clamp(0.0, 1.0) * 65535.0) as u16;
        ramp[i] = word;
        ramp[i + 256] = word;
        ramp[i + 512] = word;
    }
    ramp
}

fn lerp_ramp(from: &GammaRamp, to: &GammaRamp, t: f32) -> GammaRamp {
    let mut result: GammaRamp = [0; 768];
    for i in 0..768 {
        result[i] = (from[i] as f32 + (to[i] as f32 - from[i] as f32) * t) as u16;
    }
    result
}

fn format_key(key: i32) -> String {
    match key {
        0x70..=0x87 => format!("F{}", key - 0x6F),
        0x08 => "BACK".into(),
        0x20 => "SPACE".into(),
        k if (0x30..=0x39).contains(&k) => ((k as u8) as char).to_string(),
        k if (0x41..=0x5A).contains(&k) => ((k as u8) as char).to_string(),
        _ => format!("0x{:X}", key),
    }
}

impl AppState {
    fn enumerate_monitors(&mut self) {
        self.monitors.clear();
        self.selected_monitors.clear();
        let mut dev_num = 0;
        unsafe {
            let mut device: DISPLAY_DEVICEW = std::mem::zeroed();
            device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;

            while EnumDisplayDevicesW(null_mut(), dev_num, &mut device, 0) != 0 {
                if (device.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) != 0 {
                    let name = String::from_utf16_lossy(&device.DeviceName)
                        .trim_end_matches('\0')
                        .to_string();
                    let is_primary = (device.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0;
                    let label = if is_primary {
                        format!("Monitor {} (Primary)", dev_num + 1)
                    } else {
                        format!("Monitor {}", dev_num + 1)
                    };
                    self.monitors.push(MonitorInfo { name, label });
                    self.selected_monitors.push(is_primary);
                }
                dev_num += 1;
            }
        }
        if self.monitors.is_empty() {
            self.monitors.push(MonitorInfo {
                name: "DISPLAY".to_string(),
                label: "Default Display".to_string(),
            });
            self.selected_monitors.push(true);
        }
    }

    fn get_selected_devices(&self) -> Vec<String> {
        if self.select_all {
            self.monitors.iter().map(|m| m.name.clone()).collect()
        } else {
            self.monitors
                .iter()
                .zip(self.selected_monitors.iter())
                .filter(|(_, &sel)| sel)
                .map(|(m, _)| m.name.clone())
                .collect()
        }
    }

    fn activate(&mut self) {
        self.failed = false;
        let selected = self.get_selected_devices();
        for (name, d) in &mut self.ramps {
            if !selected.contains(name) {
                d.transition(None);
            }
        }
        self.is_active = false;
        for name in selected {
            if !self.ramps.contains_key(&name) {
                let Some(original) = gamma(&name, None) else {
                    self.failed = true;
                    continue;
                };
                self.ramps.insert(name.clone(), Device::new(original));
            }
            self.ramps
                .get_mut(&name)
                .unwrap()
                .transition(Some(self.cached_ramp));
            self.is_active = true;
        }
    }
    fn deactivate(&mut self) {
        self.is_active = false;
        for d in self.ramps.values_mut() {
            d.transition(None);
        }
    }
    fn refresh_ramp(&mut self) {
        self.cached_ramp = calculate_ramp(&self.settings);
        if self.is_active {
            self.activate();
        }
    }
    fn reset(&mut self) {
        self.settings = DisplaySettings::default();
        self.refresh_ramp();
    }
    fn tick_fade(&mut self) {
        self.ramps.retain(|name, d| {
            if !d.advance(|next| gamma(name, Some(next)).is_some()) {
                self.failed = true;
                d.target = None;
                d.progress = 1.0;
                d.restore_failed = true;
                return gamma(name, Some(&d.original)).is_none();
            }
            d.target.is_some() || d.progress < 1.0 || d.restore_failed
        });
        self.is_active = self.ramps.values().any(|d| d.target.is_some());
    }

    fn get_foreground_process(&self) -> String {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return String::new();
            }
            let mut pid: DWORD = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !handle.is_null() {
                let mut buf = [0u16; 512];
                let len = GetProcessImageFileNameW(handle, buf.as_mut_ptr(), 512);
                CloseHandle(handle);
                if len > 0 {
                    return String::from_utf16_lossy(&buf[..len as usize])
                        .split('\\')
                        .next_back()
                        .unwrap_or_default()
                        .to_string();
                }
            }
            String::new()
        }
    }

    fn key_binding_button(&mut self, ui: &mut egui::Ui, target: KeyTarget) {
        ui.horizontal(|ui| {
            let label = match target {
                KeyTarget::Toggle => I18n::tr(&self.lang, "toggleBind"),
                KeyTarget::Auto => I18n::tr(&self.lang, "bind"),
            };
            ui.label(label);
            let btn_label = match self.waiting_for_key {
                Some(t) if t == target => I18n::tr(&self.lang, "listening").to_string(),
                _ => match target {
                    KeyTarget::Toggle => format_key(self.toggle_key),
                    KeyTarget::Auto => format_key(self.auto_key),
                },
            };
            if ui.button(btn_label).clicked() {
                self.waiting_for_key = Some(target);
            }
        });
    }
}

use raw_window_handle::{HasRawWindowHandle, RawWindowHandle};
use std::sync::{Arc, Mutex};
use winapi::shared::windef::HWND;
use winapi::um::winuser::{
    PostMessageW, SetForegroundWindow, ShowWindowAsync, SW_HIDE, SW_RESTORE, WM_CLOSE,
};

struct Window {
    _tray: Option<tray_icon::TrayIcon>,
    state: Arc<Mutex<AppState>>,
    stop: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Window {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let RawWindowHandle::Win32(handle) = cc.raw_window_handle() else {
            unreachable!()
        };
        let address = handle.hwnd as usize;
        let tray = make_tray().ok();
        let state = Arc::new(Mutex::new(AppState {
            tray_available: tray.is_some(),
            ..Default::default()
        }));
        let shared = state.clone();
        let (stop, rx) = std::sync::mpsc::channel();
        // Hidden windows receive no repaint events. Keep polling independently.
        let worker = std::thread::spawn(move || {
            let hwnd = address as HWND;
            while rx
                .recv_timeout(std::time::Duration::from_millis(32))
                .is_err()
            {
                let mut app = shared.lock().unwrap();
                while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
                    match event.id.as_ref() {
                        "open" => unsafe {
                            app.hidden = false;
                            ShowWindowAsync(hwnd, SW_RESTORE);
                            SetForegroundWindow(hwnd);
                        },
                        "exit" => unsafe {
                            app.quitting = true;
                            app.hidden = false;
                            ShowWindowAsync(hwnd, SW_RESTORE);
                            PostMessageW(hwnd, WM_CLOSE, 0, 0);
                        },
                        _ => {}
                    }
                }
                if app.hidden {
                    app.poll();
                }
            }
        });
        Self {
            _tray: tray,
            state,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore();
    }
}
impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let RawWindowHandle::Win32(handle) = frame.raw_window_handle() else {
            unreachable!()
        };
        self.state.lock().unwrap().render(ctx, handle.hwnd.cast());
    }
}
impl AppState {
    fn poll(&mut self) {
        let now = self.start.elapsed().as_secs_f64();
        if let Some(target) = &self.waiting_for_key {
            for key_code in 8..255 {
                if unsafe { GetAsyncKeyState(key_code) } as u16 & 0x8000 != 0 {
                    match target {
                        KeyTarget::Toggle => self.toggle_key = key_code,
                        KeyTarget::Auto => self.auto_key = key_code,
                    }
                    self.waiting_for_key = None;
                    break;
                }
            }
        } else {
            let toggle_down = unsafe { GetAsyncKeyState(self.toggle_key) } as u16 & 0x8000 != 0;
            let auto_down = unsafe { GetAsyncKeyState(self.auto_key) } as u16 & 0x8000 != 0;

            if toggle_down && !self.last_toggle_state && !self.auto_mode {
                if self.is_active {
                    self.deactivate();
                } else {
                    self.activate();
                }
            }
            if auto_down && !self.last_auto_state {
                self.auto_mode = !self.auto_mode;
                if !self.auto_mode && self.is_active {
                    self.deactivate();
                }
            }
            self.last_toggle_state = toggle_down;
            self.last_auto_state = auto_down;
        }

        if self.auto_mode && now - self.last_check > 0.3 {
            let proc = self.get_foreground_process();
            let is_target = !proc.is_empty() && proc.eq_ignore_ascii_case(&self.target_process);
            if is_target && !self.is_active {
                self.activate();
            } else if !is_target && self.is_active {
                self.deactivate();
            }
            self.last_check = now;
        }

        self.tick_fade();
    }
    fn render(&mut self, ctx: &egui::Context, hwnd: HWND) {
        if ctx.input(|i| i.viewport().close_requested())
            && self.close_to_tray
            && self.tray_available
            && !self.quitting
        {
            self.waiting_for_key = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            // Use native visibility for both directions. Winit caches visibility
            // and skips subsequent hides after a native restore.
            self.hidden = unsafe { ShowWindowAsync(hwnd, SW_HIDE) != 0 };
        }
        if self.hidden {
            return;
        }
        self.poll();
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.heading("RustVision");
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.selectable_label(self.lang == Lang::Ru, "RU").clicked() {
                        self.lang = Lang::Ru;
                    }
                    ui.add_space(4.0);
                    if ui.selectable_label(self.lang == Lang::En, "EN").clicked() {
                        self.lang = Lang::En;
                    }
                });
            });

            ui.add_space(4.0);

            ui.group(|ui| {
                ui.horizontal(|ui| {
                    let cb = ui.checkbox(&mut self.auto_mode, I18n::tr(&self.lang, "autoMode"));
                    if cb.changed() && !self.auto_mode && self.is_active {
                        self.deactivate();
                    }
                    self.key_binding_button(ui, KeyTarget::Auto);
                });
                ui.horizontal(|ui| {
                    ui.label(I18n::tr(&self.lang, "process"));
                    ui.text_edit_singleline(&mut self.target_process);
                });
            });

            ui.group(|ui| {
                ui.set_enabled(!self.auto_mode);
                self.key_binding_button(ui, KeyTarget::Toggle);
            });

            ui.add_space(6.0);

            ui.group(|ui| {
                ui.label(I18n::tr(&self.lang, "monitors"));

                let mut select_all = self.select_all;
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut select_all, I18n::tr(&self.lang, "monitorAll"))
                        .changed()
                    {
                        self.select_all = select_all;
                        if self.is_active {
                            self.activate();
                        }
                    }
                });

                if !self.select_all {
                    let labels: Vec<String> =
                        self.monitors.iter().map(|m| m.label.clone()).collect();
                    let mut monitor_changed = false;
                    for (i, label) in labels.iter().enumerate() {
                        let r = ui.checkbox(&mut self.selected_monitors[i], label);
                        if r.changed() {
                            monitor_changed = true;
                        }
                    }
                    if monitor_changed && self.is_active {
                        self.activate();
                    }
                }
            });

            ui.add_space(6.0);

            let mut gamma_adj = self.settings.gamma - 1.0;
            let gamma_val = DisplaySettings::gamma_from_adj(gamma_adj);
            let gamma_label = format!("{}: {:.1}", I18n::tr(&self.lang, "gamma"), gamma_val);
            let gamma_resp = ui.add(
                egui::Slider::new(&mut gamma_adj, -2.5..=2.5)
                    .text(&gamma_label)
                    .step_by(0.1),
            );
            if gamma_resp.changed() {
                self.settings.gamma = DisplaySettings::gamma_from_adj(gamma_adj);
            }

            let mut brightness_val = self.settings.brightness_pct;
            let brightness_label = format!(
                "{}: {}%",
                I18n::tr(&self.lang, "brightness"),
                brightness_val.round() as i32
            );
            let brightness_resp = ui.add(
                egui::Slider::new(&mut brightness_val, 0.0..=100.0)
                    .text(&brightness_label)
                    .step_by(1.0),
            );
            if brightness_resp.changed() {
                self.settings.brightness_pct = brightness_val;
            }

            let mut contrast_val = self.settings.contrast_pct;
            let contrast_label = format!(
                "{}: {}%",
                I18n::tr(&self.lang, "contrast"),
                contrast_val.round() as i32
            );
            let contrast_resp = ui.add(
                egui::Slider::new(&mut contrast_val, 0.0..=100.0)
                    .text(&contrast_label)
                    .step_by(1.0),
            );
            if contrast_resp.changed() {
                self.settings.contrast_pct = contrast_val;
            }

            if gamma_resp.changed() || brightness_resp.changed() || contrast_resp.changed() {
                self.refresh_ramp();
            }

            ui.add_space(6.0);

            let ru = self.lang == Lang::Ru;
            if self.tray_available {
                if ui
                    .checkbox(
                        &mut self.close_to_tray,
                        if ru {
                            "Сворачивать в трей при закрытии"
                        } else {
                            "Close to tray"
                        },
                    )
                    .changed()
                {
                    self.save_failed = preference().is_none_or(|path| {
                        std::fs::create_dir_all(path.parent().unwrap())
                            .and_then(|_| std::fs::write(path, self.close_to_tray.to_string()))
                            .is_err()
                    });
                }
            } else {
                ui.label(if ru {
                    "Трей недоступен"
                } else {
                    "Tray unavailable. Closing exits."
                });
            }
            if self.save_failed {
                ui.label(if ru {
                    "Настройка не сохранена"
                } else {
                    "Could not save setting"
                });
            }
            if self.failed {
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    if ru {
                        "Ошибка гаммы дисплея"
                    } else {
                        "Display gamma operation failed"
                    },
                );
            }
            ui.horizontal(|ui| {
                if ui.button(I18n::tr(&self.lang, "reset")).clicked() {
                    self.reset();
                }
                let (status, color) = if self.is_active {
                    (I18n::tr(&self.lang, "active"), egui::Color32::LIGHT_GREEN)
                } else {
                    (I18n::tr(&self.lang, "waiting"), egui::Color32::DARK_GRAY)
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(status).color(color).strong());
                });
            });
        });

        let fading = self.ramps.values().any(|d| d.progress < 1.0);
        ctx.request_repaint_after(std::time::Duration::from_millis(if fading {
            16
        } else {
            50
        }));
    }
}

fn load_icon() -> Option<egui::IconData> {
    let icon_bytes = include_bytes!("../icon.ico");
    let img = image::load_from_memory(icon_bytes).ok()?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn main() -> Result<(), eframe::Error> {
    let icon_data = load_icon().unwrap_or_default();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([370.0, 560.0])
            .with_resizable(false)
            .with_icon(icon_data),
        ..Default::default()
    };

    eframe::run_native(
        "RustVision",
        options,
        Box::new(|_cc| Box::new(Window::new(_cc))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restores_each_monitor_after_interrupted_fade() {
        for n in [200, 900] {
            let mut d = Device::new([n; 768]);
            d.transition(Some([3000; 768]));
            assert!(d.advance(|_| true));
            assert_ne!(d.current, d.original);
            let current = d.current;
            d.transition(None);
            assert_eq!(d.from, current);
            for _ in 0..45 {
                assert!(d.advance(|_| true));
            }
            assert_eq!(d.current, [n; 768]);
        }
    }
    #[test]
    fn failed_write_preserves_last_applied_ramp() {
        let mut d = Device::new([200; 768]);
        d.transition(Some([3000; 768]));
        assert!(!d.advance(|_| false));
        assert_eq!(d.current, d.original);
        assert_eq!(d.progress, 0.0);
    }
}
