//! Island "Taskbar" tab: pinned apps grid (left), running unpinned windows
//! plus toggleable recent history (right), and a slim horizontal system tray
//! strip along the bottom.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, HWND, POINT};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap1;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MF_SEPARATOR, MF_STRING, SetForegroundWindow,
    TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
};
use windows::core::HSTRING;

use super::icons::{self, IconCache};
use super::pins::{self, PinTarget};
use super::relaunch;
use super::tasks::{self, PinKeys, TaskWindow};
use super::tray::click::{TrayClick, post_click};
use super::tray::host::Icon as TrayIcon;
use super::tray::parse::TrayId;
use super::tray::{self, sign_page};
use super::winwatch;
use crate::config::{self, Rgba};
use crate::events::AppEvent;
use crate::i18n::tr;
use crate::kept;
use crate::layout::{RectF, RectI};
use crate::log;
use crate::panels::{Ctx, Panel, PanelId};
use crate::render::device::RenderDevice;
use crate::render::image::sign_bitmap;
use crate::settings::edit::{save_key, toml_array};
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};
use crate::window::tray::{theme_menus, wants_dark_menu};

const MAX_RECENT: usize = 12;
const RECENT_FILE: &str = "dock-recent.json";

/// Split ratio and structural spacing (DIP).
const LEFT_FRAC: f32 = 0.52;
const DIVIDER_GAP: f32 = 8.0;
const TRAY_STRIP_H: f32 = 26.0;
const TRAY_TOP_GAP: f32 = 6.0;
const TRAY_SLOT: f32 = 24.0;
const TRAY_ICON: f32 = 16.0;
const TRAY_GAP: f32 = 3.0;

const PIN_TILE_MIN: f32 = 42.0;
const PIN_GAP: f32 = 5.0;
const PIN_ICON: f32 = 22.0;
const PIN_RADIUS: f32 = 10.0;

const RIGHT_HEAD_H: f32 = 22.0;
const RUN_ROW_H: f32 = 30.0;
const RECENT_ROW_H: f32 = 26.0;
const ROW_GAP: f32 = 4.0;
const ROW_RADIUS: f32 = 9.0;
const ROW_ICON: f32 = 18.0;
const RECENT_ICON: f32 = 15.0;
const CLOSE_W: f32 = 22.0;

const WHEEL_STEP_Y: f32 = 34.0;
const WHEEL_STEP_X: f32 = 42.0;
const LIVE_REFRESH_MS: u64 = 900;
const FAST_REFRESH_MS: u64 = 180;
const FAST_REFRESH_WINDOW_MS: u64 = 1200;
const TRAY_TIP_MIN_W: f32 = 72.0;
const MENU_HOLD_MS: u64 = 1500;

const GLYPH_APP: char = '\u{ECAA}';
const GLYPH_CLOSE: char = '\u{E711}';
const GLYPH_RECENT: char = '\u{E81C}';
const GLYPH_TRASH: char = '\u{E74D}';

const BADGE_H: f32 = 13.0;
const BADGE_COLOR: Rgba = Rgba(0xE5, 0x39, 0x4B, 0xFF);

/// Actions emitted by clickable regions inside `DockPanel`.
#[derive(Clone, Debug, PartialEq)]
pub enum DockAction {
    LaunchPin(usize),
    ActivateWindow(isize),
    CloseWindow(isize),
    LaunchRecent(usize),
    RemoveRecent(usize),
    ToggleRecent,
    ClearRecent,
    TrayClick(usize),
}

/// Persisted recently opened unpinned app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentEntry {
    pub key: String,
    pub name: String,
    pub target: String,
    pub exe: String,
    #[serde(default)]
    pub relaunch_file: Option<String>,
    #[serde(default)]
    pub relaunch_args: Option<String>,
}

/// Recently opened unpinned apps, newest first, capped at `MAX_RECENT`.
#[derive(Default)]
pub struct DockRecent {
    pub items: Vec<RecentEntry>,
    file: Option<PathBuf>,
}

impl DockRecent {
    pub fn load(file: PathBuf) -> DockRecent {
        let items: Vec<RecentEntry> = kept::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut items = items;
        items.truncate(MAX_RECENT);
        DockRecent { items, file: Some(file) }
    }

    pub fn add(&mut self, entry: RecentEntry) {
        if entry.key.is_empty() || entry.target.is_empty() {
            return;
        }
        self.items.retain(|i| !i.key.eq_ignore_ascii_case(&entry.key));
        self.items.insert(0, entry);
        self.items.truncate(MAX_RECENT);
        self.save();
    }

    pub fn remove_key(&mut self, key: &str) {
        let before = self.items.len();
        self.items.retain(|i| !i.key.eq_ignore_ascii_case(key));
        if self.items.len() != before {
            self.save();
        }
    }

    pub fn clear(&mut self) {
        if !self.items.is_empty() {
            self.items.clear();
            self.save();
        }
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        if let Err(e) = write_recent(&self.items, file) {
            log::debug(&format!("dock recent save failed: {e}"));
        }
    }
}

fn write_recent(items: &[RecentEntry], file: &Path) -> io::Result<()> {
    let json = serde_json::to_vec(items).map_err(io::Error::other)?;
    kept::write(file, json)
}

/// Geometric regions of the Dock tab for drawing, scrolling, and hit-testing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockLayout {
    pub left: RectF,
    pub divider_x: f32,
    pub right_head: RectF,
    pub right_list: RectF,
    pub tray_line_y: Option<f32>,
    pub tray: Option<RectF>,
}

pub fn layout(area: RectF, show_tray: bool) -> DockLayout {
    let (body_h, tray_line_y, tray) = if show_tray && area.h > TRAY_STRIP_H + TRAY_TOP_GAP + 40.0 {
        let tray_y = area.y + area.h - TRAY_STRIP_H;
        let line_y = tray_y - TRAY_TOP_GAP / 2.0;
        let bh = (tray_y - TRAY_TOP_GAP - area.y).max(40.0);
        (bh, Some(line_y), Some(RectF { x: area.x, y: tray_y, w: area.w, h: TRAY_STRIP_H }))
    } else {
        (area.h, None, None)
    };
    let usable_w = (area.w - DIVIDER_GAP).max(120.0);
    let left_w = (usable_w * LEFT_FRAC).floor();
    let divider_x = area.x + left_w + DIVIDER_GAP / 2.0;
    let right_x = area.x + left_w + DIVIDER_GAP;
    let right_w = (area.x + area.w - right_x).max(60.0);
    let left = RectF { x: area.x, y: area.y, w: left_w, h: body_h };
    let right_head = RectF { x: right_x, y: area.y, w: right_w, h: RIGHT_HEAD_H };
    let right_list = RectF { x: right_x, y: area.y + RIGHT_HEAD_H + 2.0, w: right_w, h: (body_h - RIGHT_HEAD_H - 2.0).max(20.0) };
    DockLayout { left, divider_x, right_head, right_list, tray_line_y, tray }
}

/// Computes columns and square tile rect for the pinned grid.
pub fn pin_grid(left: RectF) -> (usize, f32) {
    let cols = (((left.w + PIN_GAP) / (PIN_TILE_MIN + PIN_GAP)).floor() as usize).max(3);
    let tile = ((left.w - PIN_GAP * (cols - 1) as f32) / cols as f32).max(28.0);
    (cols, tile)
}

fn pin_tile_rect(left: RectF, index: usize, cols: usize, tile: f32, scroll: f32) -> RectF {
    let col = index % cols;
    let row = index / cols;
    RectF {
        x: left.x + col as f32 * (tile + PIN_GAP),
        y: left.y + row as f32 * (tile + PIN_GAP) - scroll,
        w: tile,
        h: tile,
    }
}

/// Partitioned pinned slot metadata.
struct PinSlot {
    entry: String,
    keys: PinKeys,
    label: String,
    windows: Vec<isize>,
    active: bool,
    cycle: usize,
}

/// Unpinned running window displayed in the right pane.
#[derive(Clone, Debug)]
struct RunningRow {
    hwnd: isize,
    title: String,
    exe: String,
    aumid: Option<String>,
    active: bool,
    minimised: bool,
}

/// Pure partitioning of `windows` into `(pin_index -> hwnds, unpinned_windows)`.
pub fn partition_windows(windows: &[TaskWindow], pins: &[PinKeys]) -> (Vec<Vec<isize>>, Vec<TaskWindow>) {
    let mut by_pin: Vec<Vec<isize>> = vec![Vec::new(); pins.len()];
    let mut unpinned = Vec::new();
    for w in windows {
        let matched = pins
            .iter()
            .position(|p| match (&p.aumid, &w.aumid) {
                (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a.eq_ignore_ascii_case(b),
                _ => false,
            })
            .or_else(|| pins.iter().position(|p| tasks::matches_pin(w, p)));
        match matched {
            Some(i) => by_pin[i].push(w.hwnd),
            None => unpinned.push(w.clone()),
        }
    }
    (by_pin, unpinned)
}

/// Filters recent entries so apps that are pinned or already open are not duplicated.
pub fn visible_recent<'a>(recent: &'a [RecentEntry], pins: &[PinKeys], running: &[TaskWindow]) -> Vec<&'a RecentEntry> {
    recent
        .iter()
        .filter(|r| {
            let synth = TaskWindow { hwnd: 0, title: r.name.clone(), aumid: None, exe: r.exe.clone() };
            let is_pinned = pins.iter().any(|p| {
                p.exe.as_deref().is_some_and(|e| !r.exe.is_empty() && e.eq_ignore_ascii_case(&r.exe))
                    || tasks::matches_pin(&synth, p)
                    || p.aumid.as_deref().is_some_and(|id| r.target.eq_ignore_ascii_case(&format!("shell:AppsFolder\\{id}")))
            });
            if is_pinned {
                return false;
            }
            let is_running = running.iter().any(|w| {
                if !r.exe.is_empty() && !w.exe.is_empty() && r.exe.eq_ignore_ascii_case(&w.exe) {
                    return true;
                }
                w.aumid.as_deref().is_some_and(|id| r.target.eq_ignore_ascii_case(&format!("shell:AppsFolder\\{id}")))
            });
            !is_running
        })
        .collect()
}

/// Chooses the window to activate when clicking a multi-window pinned app:
/// brings the top-most window forward if inactive, or cycles past the current
/// foreground window if already active.
pub fn next_pin_window(windows: &[isize], active: bool, foreground: Option<isize>, cycle: usize) -> Option<(isize, usize)> {
    if windows.is_empty() {
        return None;
    }
    if !active {
        return Some((windows[0], 0));
    }
    let cur = foreground.and_then(|fg| windows.iter().position(|&h| h == fg)).unwrap_or(cycle % windows.len());
    let next = (cur + 1) % windows.len();
    Some((windows[next], next))
}

/// Computes the empty right-hand tooltip rect inside the tray strip if there is
/// enough spare width after the icons; returns `None` when icons fill the strip.
pub fn tray_tip_in_strip(tray_r: RectF, icon_count: usize, scroll: f32) -> Option<RectF> {
    if icon_count == 0 {
        return None;
    }
    let icons_w = (icon_count as f32 * (TRAY_SLOT + TRAY_GAP) - TRAY_GAP).max(0.0);
    let icons_end = tray_r.x + icons_w - scroll;
    let tip_x = icons_end + 8.0;
    let tip_w = tray_r.x + tray_r.w - tip_x;
    (tip_w >= TRAY_TIP_MIN_W).then_some(RectF { x: tip_x, y: tray_r.y, w: tip_w, h: tray_r.h })
}

pub struct DockPanel {
    pins: Vec<PinSlot>,
    pins_loaded: bool,
    pins_source: Option<Vec<String>>,
    running: Vec<RunningRow>,
    recent: DockRecent,
    visible_recent_keys: Vec<String>,
    show_recent: bool,
    show_tray: bool,
    is_open: bool,
    tray_icons: Vec<TrayIcon>,
    tray_bitmaps: HashMap<(TrayId, isize, i32, bool), Option<ID2D1Bitmap1>>,
    icons: IconCache,
    pin_bitmaps: HashMap<String, Option<ID2D1Bitmap1>>,
    run_bitmaps: HashMap<String, Option<ID2D1Bitmap1>>,
    recent_bitmaps: HashMap<String, Option<ID2D1Bitmap1>>,
    left_scroll: f32,
    right_scroll: f32,
    tray_scroll: f32,
    pointer: (f32, f32),
    last_layout: Option<DockLayout>,
    hovered_tray: Option<usize>,
    last_refresh: Option<Instant>,
    fast_refresh_until: Option<Instant>,
    last_dev: Option<RenderDevice>,
    last_scale: f32,
    icon_scale: f32,
    last_dark: bool,
    hold_until: Option<Instant>,
    swallow_tray_up: bool,
}

impl DockPanel {
    pub fn new() -> DockPanel {
        let recent = DockRecent::load(config::data_dir().join(RECENT_FILE));
        DockPanel {
            pins: Vec::new(),
            pins_loaded: false,
            pins_source: None,
            running: Vec::new(),
            recent,
            visible_recent_keys: Vec::new(),
            show_recent: true,
            show_tray: true,
            is_open: false,
            tray_icons: Vec::new(),
            tray_bitmaps: HashMap::new(),
            icons: IconCache::default(),
            pin_bitmaps: HashMap::new(),
            run_bitmaps: HashMap::new(),
            recent_bitmaps: HashMap::new(),
            left_scroll: 0.0,
            right_scroll: 0.0,
            tray_scroll: 0.0,
            pointer: (-1.0, -1.0),
            last_layout: None,
            hovered_tray: None,
            last_refresh: None,
            fast_refresh_until: None,
            last_dev: None,
            last_scale: 1.0,
            icon_scale: 0.0,
            last_dark: true,
            hold_until: None,
            swallow_tray_up: false,
        }
    }

    fn sync_scale(&mut self, scale: f32) {
        self.last_scale = scale;
        if (scale - self.icon_scale).abs() > 0.01 {
            self.icons.clear();
            self.pin_bitmaps.clear();
            self.run_bitmaps.clear();
            self.recent_bitmaps.clear();
            self.tray_bitmaps.clear();
            self.icon_scale = scale;
        }
    }

    fn note_close(&mut self) {
        self.fast_refresh_until = Some(Instant::now() + Duration::from_millis(FAST_REFRESH_WINDOW_MS));
    }

    fn sync_cfg(&mut self, cfg: &config::Config) {
        self.show_recent = cfg.dock.show_recent;
        self.show_tray = cfg.dock.tray;
        if !self.pins_loaded || self.pins_source != cfg.taskbar.pinned {
            self.load_pins(cfg);
        }
    }

    fn rebuild_pins(&mut self, entries: Vec<String>) {
        let known = pins::Known::new(pins::keys_for);
        self.pins = entries
            .iter()
            .map(|e| {
                let keys = known.keys(e);
                let label = pin_label(e, &keys);
                PinSlot { entry: e.clone(), keys, label, windows: Vec::new(), active: false, cycle: 0 }
            })
            .collect();
        self.pins_loaded = true;
    }

    fn load_pins(&mut self, cfg: &config::Config) {
        let (entries, saved_source) = match &cfg.taskbar.pinned {
            Some(list) => (list.clone(), Some(list.clone())),
            None => {
                let imported = pins::import_windows_pins();
                let source = if !imported.is_empty() {
                    if let Err(e) = save_key("taskbar", "pinned", &toml_array(&imported)) {
                        log::debug(&format!("dock panel: saving imported pins failed: {e}"));
                        None
                    } else {
                        Some(imported.clone())
                    }
                } else {
                    None
                };
                (imported, source)
            }
        };
        self.rebuild_pins(entries);
        self.pins_source = saved_source;
        self.refresh_pin_icons();
    }

    fn refresh_pin_icons(&mut self) {
        let Some(dev) = self.last_dev.clone() else { return };
        let px = icons::native_icon_px(PIN_ICON, self.last_scale);
        let live: HashSet<String> = self.pins.iter().map(|s| s.entry.clone()).collect();
        self.pin_bitmaps.retain(|k, _| live.contains(k));
        for slot in &self.pins {
            if self.pin_bitmaps.contains_key(&slot.entry) {
                continue;
            }
            let mut sources = vec![slot.entry.clone()];
            if let Some(id) = &slot.keys.aumid {
                sources.push(id.clone());
            }
            if let Some(exe) = &slot.keys.exe {
                sources.push(exe.clone());
            }
            let bmp = self.icons.get(&dev, &slot.entry, &sources, px);
            self.pin_bitmaps.insert(slot.entry.clone(), bmp);
        }
    }

    fn refresh_windows(&mut self) {
        let all = winwatch::enum_tasks();
        let front = winwatch::foreground();
        let pin_keys: Vec<PinKeys> = self.pins.iter().map(|s| s.keys.clone()).collect();
        let (by_pin, unpinned) = partition_windows(&all, &pin_keys);

        for (slot, hwnds) in self.pins.iter_mut().zip(by_pin) {
            slot.active = front.is_some_and(|f| hwnds.contains(&f));
            slot.windows = hwnds;
        }

        self.running = unpinned
            .iter()
            .map(|w| RunningRow {
                hwnd: w.hwnd,
                title: if w.title.is_empty() { window_fallback_name(w) } else { w.title.clone() },
                exe: w.exe.clone(),
                aumid: w.aumid.clone(),
                active: front == Some(w.hwnd),
                minimised: winwatch::is_minimised(w.hwnd),
            })
            .collect();

        let filtered = visible_recent(&self.recent.items, &pin_keys, &unpinned);
        self.visible_recent_keys = filtered.iter().map(|r| r.key.clone()).collect();

        if let Some(dev) = self.last_dev.clone() {
            let run_px = icons::native_icon_px(ROW_ICON, self.last_scale);
            let mut live_keys = HashSet::new();
            for row in &self.running {
                let key = running_icon_key(row);
                live_keys.insert(key.clone());
                let mut sources = Vec::with_capacity(3);
                if !row.exe.is_empty() && !icons::has_icon(&row.exe) {
                    sources.push(icons::window_source(row.hwnd));
                }
                if let Some(id) = &row.aumid {
                    sources.push(id.clone());
                }
                if !row.exe.is_empty() {
                    sources.push(row.exe.clone());
                }
                if !self.run_bitmaps.contains_key(&key) {
                    let bmp = self.icons.get(&dev, &key, &sources, run_px);
                    self.run_bitmaps.insert(key, bmp);
                }
            }
            self.run_bitmaps.retain(|k, _| live_keys.contains(k));

            let rec_px = icons::native_icon_px(RECENT_ICON, self.last_scale);
            let rec_entries: Vec<RecentEntry> = self
                .visible_recent_keys
                .iter()
                .filter_map(|k| self.recent.items.iter().find(|r| &r.key == k).cloned())
                .collect();
            let mut rec_live = HashSet::new();
            for r in &rec_entries {
                rec_live.insert(r.key.clone());
                if !self.recent_bitmaps.contains_key(&r.key) {
                    let mut sources = vec![r.target.clone()];
                    if !r.exe.is_empty() {
                        sources.push(r.exe.clone());
                    }
                    let bmp = self.icons.get(&dev, &r.key, &sources, rec_px);
                    self.recent_bitmaps.insert(r.key.clone(), bmp);
                }
            }
            self.recent_bitmaps.retain(|k, _| rec_live.contains(k));
        }
        self.last_refresh = Some(Instant::now());
    }

    fn refresh_tray(&mut self) {
        if !self.show_tray || !super::tray_exists() {
            self.tray_icons.clear();
            self.tray_bitmaps.clear();
            return;
        }
        let all = super::tray_snapshot();
        let visible: Vec<TrayIcon> = all
            .into_iter()
            .filter(|t| !t.hidden && tray::windows_sign(t.id) != Some(tray::Sign::Replaced))
            .collect();
        let live: HashSet<(TrayId, isize)> = visible
            .iter()
            .filter_map(|i| Some((i.id, i.icon.as_ref()?.handle().0 as isize)))
            .collect();
        self.tray_bitmaps.retain(|(id, h, ..), _| live.contains(&(*id, *h)));
        self.tray_icons = visible;
        self.prepare_tray_bitmaps();
    }

    fn prepare_tray_bitmaps(&mut self) {
        let Some(dev) = self.last_dev.clone() else { return };
        let px = icons::native_icon_px(TRAY_ICON, self.last_scale);
        let dark = self.last_dark;
        for i in 0..self.tray_icons.len() {
            let Some(h) = self.tray_icons[i].icon.as_ref().map(|ic| ic.handle()) else { continue };
            let key = (self.tray_icons[i].id, h.0 as isize, px, dark);
            if self.tray_bitmaps.contains_key(&key) {
                continue;
            }
            let b = sign_bitmap(&dev, h, px.max(1) as u32, dark)
                .map_err(|e| log::debug(&format!("dock panel tray bitmap failed: {e}")))
                .ok();
            self.tray_bitmaps.insert(key, b);
        }
    }

    fn cached_tray_bitmap(&self, icon: &TrayIcon, scale: f32, dark: bool) -> Option<ID2D1Bitmap1> {
        let h = icon.icon.as_ref()?.handle();
        let px = icons::native_icon_px(TRAY_ICON, scale);
        let key = (icon.id, h.0 as isize, px, dark);
        self.tray_bitmaps.get(&key).and_then(Clone::clone)
    }

    fn record_foreground_recent(&mut self) {
        if !self.show_recent {
            return;
        }
        let Some(hwnd) = winwatch::foreground() else { return };
        if winwatch::is_this_program(hwnd) {
            return;
        }
        let Some(w) = winwatch::task(HWND(hwnd as *mut _)) else { return };
        let pin_keys: Vec<PinKeys> = self.pins.iter().map(|s| s.keys.clone()).collect();
        let (_, unpinned) = partition_windows(std::slice::from_ref(&w), &pin_keys);
        if unpinned.is_empty() {
            return;
        }
        let target = pins::entry_for_window(&w);
        if target.is_empty() {
            return;
        }
        let rl = relaunch::of_window(hwnd);
        let name = rl
            .as_ref()
            .and_then(|(_, n)| n.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| window_fallback_name(&w));
        let key = w
            .aumid
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .unwrap_or_else(|| w.exe.to_lowercase());
        if key.is_empty() {
            return;
        }
        self.recent.add(RecentEntry {
            key,
            name,
            target,
            exe: w.exe,
            relaunch_file: rl.as_ref().map(|(l, _)| l.file.clone()),
            relaunch_args: rl.as_ref().map(|(l, _)| l.args.clone()),
        });
    }

    fn tray_slot_rect(&self, index: usize) -> Option<RectF> {
        let tray_r = self.last_layout?.tray?;
        let x = tray_r.x + index as f32 * (TRAY_SLOT + TRAY_GAP) - self.tray_scroll;
        Some(RectF { x, y: tray_r.y + (tray_r.h - TRAY_SLOT) / 2.0, w: TRAY_SLOT, h: TRAY_SLOT })
    }

    fn tray_hit_at(&self, x: f32, y: f32) -> Option<usize> {
        let tray_r = self.last_layout?.tray?;
        if !tray_r.contains(x, y) {
            return None;
        }
        (0..self.tray_icons.len()).find(|&i| self.tray_slot_rect(i).is_some_and(|r| r.contains(x, y)))
    }

    fn publish_tray_rects(&self, ctx: &Ctx) {
        if !super::tray_exists() {
            return;
        }
        let s = ctx.scale;
        let (ox, oy) = ctx.origin;
        let rects: Vec<(TrayId, RectI)> = self
            .tray_icons
            .iter()
            .enumerate()
            .filter_map(|(i, ic)| {
                let r = self.tray_slot_rect(i)?;
                Some((
                    ic.id,
                    RectI {
                        left: ox + (r.x * s).round() as i32,
                        top: oy + (r.y * s).round() as i32,
                        right: ox + ((r.x + r.w) * s).round() as i32,
                        bottom: oy + ((r.y + r.h) * s).round() as i32,
                    },
                ))
            })
            .collect();
        super::tray_set_rects(rects);
    }

    fn forward_tray_click(&mut self, index: usize, click: TrayClick, ctx: &Ctx) {
        let Some(icon) = self.tray_icons.get(index).cloned() else { return };
        if let Some(page) = sign_page(icon.id) {
            if click != TrayClick::Double {
                crate::controls::system::open(page);
            }
            return;
        }
        self.publish_tray_rects(ctx);
        if click == TrayClick::Right {
            self.hold_until = Some(Instant::now() + Duration::from_millis(MENU_HOLD_MS));
        }
        let silent = super::tray_is_silent(icon.id);
        let pt = cursor_pos();
        if !post_click(&icon, click, pt) {
            super::tray_remove_window(icon.hwnd);
            self.refresh_tray();
        } else if silent {
            super::tray_ask_silent();
            if click == TrayClick::Left && !icon.exe.is_empty() {
                crate::controls::system::open(&icon.exe);
            }
        }
    }

    fn pin_hit_at(&self, x: f32, y: f32) -> Option<usize> {
        let left = self.last_layout?.left;
        if !left.contains(x, y) {
            return None;
        }
        let (cols, tile) = pin_grid(left);
        (0..self.pins.len()).find(|&i| pin_tile_rect(left, i, cols, tile, self.left_scroll).contains(x, y))
    }

    fn running_hit_at(&self, x: f32, y: f32) -> Option<usize> {
        let list = self.last_layout?.right_list;
        if !list.contains(x, y) {
            return None;
        }
        let mut cy = list.y - self.right_scroll;
        for (i, _) in self.running.iter().enumerate() {
            let r = RectF { x: list.x, y: cy, w: list.w, h: RUN_ROW_H };
            if r.contains(x, y) {
                return Some(i);
            }
            cy += RUN_ROW_H + ROW_GAP;
        }
        None
    }

    fn recent_hit_at(&self, x: f32, y: f32) -> Option<usize> {
        if !self.show_recent || self.visible_recent_keys.is_empty() {
            return None;
        }
        let list = self.last_layout?.right_list;
        if !list.contains(x, y) {
            return None;
        }
        let mut cy = list.y - self.right_scroll;
        if !self.running.is_empty() {
            cy += self.running.len() as f32 * (RUN_ROW_H + ROW_GAP) + 6.0;
        }
        cy += 18.0; // "Recent" sub-header
        for i in 0..self.visible_recent_keys.len() {
            let r = RectF { x: list.x, y: cy, w: list.w, h: RECENT_ROW_H };
            if r.contains(x, y) {
                return Some(i);
            }
            cy += RECENT_ROW_H + ROW_GAP;
        }
        None
    }

    fn toggle_pin_entry(&mut self, entry: String, add: bool, ctx: &Ctx) {
        let cur = ctx.cfg.taskbar.pinned.clone().unwrap_or_else(|| self.pins.iter().map(|s| s.entry.clone()).collect());
        let next = if add {
            pins::pinned_with(&cur, &entry)
        } else {
            cur.into_iter().filter(|e| !e.eq_ignore_ascii_case(&entry)).collect()
        };
        if let Err(e) = save_key("taskbar", "pinned", &toml_array(&next)) {
            log::debug(&format!("dock panel: saving pins failed: {e}"));
        }
        if !add {
            pins::unpin_from_windows(&entry);
        }
        self.rebuild_pins(next.clone());
        self.pins_source = Some(next);
        self.refresh_pin_icons();
        self.refresh_windows();
    }

    fn launch_recent(&self, index: usize) {
        let Some(key) = self.visible_recent_keys.get(index) else { return };
        let Some(entry) = self.recent.items.iter().find(|r| &r.key == key) else { return };
        if let (Some(file), Some(args)) = (&entry.relaunch_file, &entry.relaunch_args) {
            let l = relaunch::Launch { file: file.clone(), args: args.clone() };
            if relaunch::open(&l) {
                return;
            }
        }
        pins::launch(&entry.target);
    }

    fn draw_underglow(p: &mut Painter, rect: RectF, radius: f32, active: bool, running: bool, pill_w: f32, accent: Rgba) {
        let theme = p.theme.clone();
        if active {
            p.round_rect(rect, radius, Rgba(theme.text.0, theme.text.1, theme.text.2, 0x1E));
            p.push_clip(rect);
            p.glow(rect.x + rect.w / 2.0, rect.y + rect.h + 1.0, (rect.w * 0.62).max(20.0), Rgba(accent.0, accent.1, accent.2, 0x70));
            p.pop_clip();
            let pill = RectF { x: rect.x + (rect.w - pill_w) / 2.0, y: rect.y + rect.h - 4.0, w: pill_w, h: 2.5 };
            p.round_rect(pill, 1.25, accent);
        } else if running {
            p.round_rect(rect, radius, Rgba(theme.text.0, theme.text.1, theme.text.2, 0x0C));
            p.push_clip(rect);
            p.glow(rect.x + rect.w / 2.0, rect.y + rect.h + 1.0, (rect.w * 0.55).max(18.0), Rgba(accent.0, accent.1, accent.2, 0x42));
            p.pop_clip();
            let pill = RectF { x: rect.x + (rect.w - 8.0) / 2.0, y: rect.y + rect.h - 4.0, w: 8.0, h: 2.5 };
            p.round_rect(pill, 1.25, Rgba(accent.0, accent.1, accent.2, 0xCC));
        } else {
            p.round_rect(rect, radius, Rgba(theme.text.0, theme.text.1, theme.text.2, 0x06));
        }
    }

    fn show_pin_menu(&mut self, index: usize, ctx: &Ctx) {
        let Some(slot) = self.pins.get(index) else { return };
        let entry = slot.entry.clone();
        let hwnds = slot.windows.clone();
        let dark = wants_dark_menu(ctx.cfg.active_theme());
        let mut items = vec![(1u32, tr("New window"))];
        if hwnds.len() == 1 {
            items.push((2, tr("Close window")));
        } else if hwnds.len() > 1 {
            items.push((2, tr("Close all windows")));
        }
        items.push((0, ""));
        items.push((3, tr("Unpin from taskbar")));
        self.hold_until = Some(Instant::now() + Duration::from_millis(10_000));
        let chosen = popup_menu(ctx.hwnd, &items, dark);
        self.hold_until = None;
        match chosen {
            Some(1) => {
                pins::launch(&entry);
                ctx.tx.send(AppEvent::CloseIsland);
            }
            Some(2) => {
                for h in hwnds {
                    winwatch::close(h);
                }
                self.note_close();
                self.refresh_windows();
            }
            Some(3) => self.toggle_pin_entry(entry, false, ctx),
            _ => {}
        }
    }

    fn show_running_menu(&mut self, index: usize, ctx: &Ctx) {
        let Some(row) = self.running.get(index).cloned() else { return };
        let dark = wants_dark_menu(ctx.cfg.active_theme());
        let items = vec![
            (1u32, tr("Pin to taskbar")),
            (2, tr("Close window")),
            (3, tr("End task")),
        ];
        self.hold_until = Some(Instant::now() + Duration::from_millis(10_000));
        let chosen = popup_menu(ctx.hwnd, &items, dark);
        self.hold_until = None;
        match chosen {
            Some(1) => {
                let tw = TaskWindow { hwnd: row.hwnd, title: row.title, aumid: row.aumid, exe: row.exe };
                let entry = pins::entry_for_window(&tw);
                if !entry.is_empty() {
                    self.toggle_pin_entry(entry, true, ctx);
                }
            }
            Some(2) => {
                winwatch::close(row.hwnd);
                self.note_close();
                self.refresh_windows();
            }
            Some(3) => {
                end_window_process(row.hwnd, &row.exe);
                self.note_close();
                self.refresh_windows();
            }
            _ => {}
        }
    }

    fn show_recent_menu(&mut self, index: usize, ctx: &Ctx) {
        let Some(key) = self.visible_recent_keys.get(index).cloned() else { return };
        let Some(entry) = self.recent.items.iter().find(|r| r.key == key).cloned() else { return };
        let dark = wants_dark_menu(ctx.cfg.active_theme());
        let items = vec![(1u32, tr("Pin to taskbar")), (2, tr("Remove from recent"))];
        self.hold_until = Some(Instant::now() + Duration::from_millis(10_000));
        let chosen = popup_menu(ctx.hwnd, &items, dark);
        self.hold_until = None;
        match chosen {
            Some(1) => self.toggle_pin_entry(entry.target, true, ctx),
            Some(2) => {
                self.recent.remove_key(&key);
                self.refresh_windows();
            }
            _ => {}
        }
    }

    fn left_max_scroll(&self, left: RectF) -> f32 {
        let (cols, tile) = pin_grid(left);
        let rows = self.pins.len().div_ceil(cols);
        let content_h = if rows == 0 { 0.0 } else { rows as f32 * tile + (rows - 1) as f32 * PIN_GAP };
        (content_h - left.h).max(0.0)
    }

    fn right_max_scroll(&self, list: RectF) -> f32 {
        let mut h = self.running.len() as f32 * (RUN_ROW_H + ROW_GAP);
        if self.show_recent && !self.visible_recent_keys.is_empty() {
            if !self.running.is_empty() {
                h += 6.0;
            }
            h += 18.0 + self.visible_recent_keys.len() as f32 * (RECENT_ROW_H + ROW_GAP);
        }
        (h - list.h).max(0.0)
    }

    fn tray_max_scroll(&self, tray_r: RectF) -> f32 {
        let n = self.tray_icons.len();
        let w = if n == 0 { 0.0 } else { n as f32 * TRAY_SLOT + (n - 1) as f32 * TRAY_GAP };
        (w - tray_r.w).max(0.0)
    }
}

impl Panel for DockPanel {
    fn id(&self) -> PanelId {
        PanelId::Dock
    }

    fn on_open(&mut self, ctx: &mut Ctx) {
        let prev_scale = self.icon_scale;
        let prev_dark = self.last_dark;
        let prev_recent = self.show_recent;
        let prev_tray = self.show_tray;
        let prev_pins_source = self.pins_source.clone();
        self.is_open = true;
        self.last_dev = Some(ctx.dev.clone());
        self.sync_scale(ctx.scale);
        self.last_dark = wants_dark_menu(ctx.cfg.active_theme());
        self.sync_cfg(ctx.cfg);
        let state_changed = (prev_scale - self.icon_scale).abs() > 0.01
            || prev_dark != self.last_dark
            || prev_recent != self.show_recent
            || prev_tray != self.show_tray
            || prev_pins_source != self.pins_source;
        self.refresh_pin_icons();
        if state_changed || self.last_refresh.is_none_or(|t| t.elapsed() >= Duration::from_millis(FAST_REFRESH_MS)) {
            self.refresh_windows();
        }
        self.refresh_tray();
    }

    fn on_close(&mut self, _ctx: &mut Ctx) {
        self.is_open = false;
        self.pointer = (-1.0, -1.0);
        self.hovered_tray = None;
        self.hold_until = None;
    }

    fn tick_ms(&self) -> Option<u32> {
        let fast = self.fast_refresh_until.is_some_and(|until| Instant::now() < until);
        Some(if fast { 200 } else { 1000 })
    }

    fn on_tick(&mut self, ctx: &mut Ctx) -> bool {
        self.last_dev = Some(ctx.dev.clone());
        let prev_scale = self.icon_scale;
        self.sync_scale(ctx.scale);
        let dark = wants_dark_menu(ctx.cfg.active_theme());
        let dark_changed = dark != self.last_dark;
        self.last_dark = dark;
        let scale_changed = (prev_scale - self.icon_scale).abs() > 0.01;
        let mut changed = false;
        if scale_changed {
            self.refresh_pin_icons();
            changed = true;
        }
        if dark_changed || scale_changed {
            self.prepare_tray_bitmaps();
            changed = true;
        }
        let fast = self.fast_refresh_until.is_some_and(|until| Instant::now() < until);
        let refresh_after = if fast { FAST_REFRESH_MS } else { LIVE_REFRESH_MS };
        if self.last_refresh.is_none_or(|t| t.elapsed() >= Duration::from_millis(refresh_after)) {
            self.refresh_windows();
            changed = true;
        }
        changed
    }

    fn holds_open(&self) -> bool {
        self.hold_until.is_some_and(|until| Instant::now() < until)
    }

    fn on_hover(&mut self, x: f32, y: f32) {
        self.pointer = (x, y);
        self.hovered_tray = self.tray_hit_at(x, y);
    }

    fn on_pointer_move(&mut self, x: f32, y: f32) -> bool {
        self.pointer = (x, y);
        let next = self.tray_hit_at(x, y);
        if next != self.hovered_tray {
            self.hovered_tray = next;
            true
        } else {
            false
        }
    }

    fn on_pointer_leave(&mut self) -> bool {
        self.pointer = (-1.0, -1.0);
        self.hovered_tray.take().is_some()
    }

    fn on_wheel(&mut self, delta: i32) -> bool {
        let Some(lay) = self.last_layout else { return false };
        let (px, py) = self.pointer;
        let steps = delta as f32 / 120.0;
        if let Some(tray_r) = lay.tray
            && tray_r.contains(px, py)
        {
            let max = self.tray_max_scroll(tray_r);
            let next = (self.tray_scroll - steps * WHEEL_STEP_X).clamp(0.0, max);
            if (next - self.tray_scroll).abs() > 0.1 {
                self.tray_scroll = next;
                self.hovered_tray = self.tray_hit_at(px, py);
                return true;
            }
            return false;
        }
        if lay.left.contains(px, py) {
            let max = self.left_max_scroll(lay.left);
            let next = (self.left_scroll - steps * WHEEL_STEP_Y).clamp(0.0, max);
            if (next - self.left_scroll).abs() > 0.1 {
                self.left_scroll = next;
                return true;
            }
            return false;
        }
        if lay.right_list.contains(px, py) || lay.right_head.contains(px, py) {
            let max = self.right_max_scroll(lay.right_list);
            let next = (self.right_scroll - steps * WHEEL_STEP_Y).clamp(0.0, max);
            if (next - self.right_scroll).abs() > 0.1 {
                self.right_scroll = next;
                return true;
            }
            return false;
        }
        false
    }

    fn on_event(&mut self, e: &AppEvent, ctx: &mut Ctx) -> bool {
        self.last_dev = Some(ctx.dev.clone());
        self.sync_scale(ctx.scale);
        self.last_dark = wants_dark_menu(ctx.cfg.active_theme());
        match e {
            AppEvent::ConfigChanged => {
                self.sync_cfg(ctx.cfg);
                if self.is_open {
                    self.refresh_pin_icons();
                    self.refresh_windows();
                    self.refresh_tray();
                    true
                } else {
                    self.last_refresh = None;
                    false
                }
            }
            AppEvent::TrayChanged => {
                if self.is_open {
                    self.refresh_tray();
                    true
                } else {
                    false
                }
            }
            AppEvent::ForegroundChanged => {
                self.sync_cfg(ctx.cfg);
                self.record_foreground_recent();
                if self.is_open {
                    self.refresh_windows();
                    true
                } else {
                    self.last_refresh = None;
                    false
                }
            }
            _ => false,
        }
    }

    fn on_action(&mut self, a: &Action, ctx: &mut Ctx) -> bool {
        let Action::Dock(da) = a else { return false };
        match *da {
            DockAction::LaunchPin(i) => {
                let Some(slot) = self.pins.get_mut(i) else { return false };
                if slot.windows.is_empty() {
                    pins::launch(&slot.entry);
                } else if slot.windows.len() == 1 {
                    let h = slot.windows[0];
                    if slot.active {
                        winwatch::minimize(h);
                    } else {
                        winwatch::activate(h);
                    }
                } else if let Some((target, next_cycle)) = next_pin_window(&slot.windows, slot.active, winwatch::foreground(), slot.cycle) {
                    slot.cycle = next_cycle;
                    winwatch::activate(target);
                }
                ctx.tx.send(AppEvent::CloseIsland);
                true
            }
            DockAction::ActivateWindow(hwnd) => {
                let active = self.running.iter().any(|r| r.hwnd == hwnd && r.active);
                if active {
                    winwatch::minimize(hwnd);
                } else {
                    winwatch::activate(hwnd);
                }
                ctx.tx.send(AppEvent::CloseIsland);
                true
            }
            DockAction::CloseWindow(hwnd) => {
                winwatch::close(hwnd);
                self.note_close();
                self.refresh_windows();
                true
            }
            DockAction::LaunchRecent(i) => {
                self.launch_recent(i);
                ctx.tx.send(AppEvent::CloseIsland);
                true
            }
            DockAction::RemoveRecent(i) => {
                if let Some(key) = self.visible_recent_keys.get(i).cloned() {
                    self.recent.remove_key(&key);
                    self.refresh_windows();
                }
                true
            }
            DockAction::ToggleRecent => {
                let next = !self.show_recent;
                self.show_recent = next;
                if let Err(e) = save_key("dock", "show_recent", if next { "true" } else { "false" }) {
                    log::debug(&format!("dock panel: saving show_recent failed: {e}"));
                }
                self.refresh_windows();
                true
            }
            DockAction::ClearRecent => {
                self.recent.clear();
                self.refresh_windows();
                true
            }
            DockAction::TrayClick(i) => {
                if std::mem::take(&mut self.swallow_tray_up) {
                    return false;
                }
                self.forward_tray_click(i, TrayClick::Left, ctx);
                false
            }
        }
    }

    fn on_right_action(&mut self, x: f32, y: f32, ctx: &mut Ctx) -> bool {
        if let Some(i) = self.tray_hit_at(x, y) {
            self.forward_tray_click(i, TrayClick::Right, ctx);
            return true;
        }
        if let Some(i) = self.pin_hit_at(x, y) {
            self.show_pin_menu(i, ctx);
            return true;
        }
        if let Some(i) = self.running_hit_at(x, y) {
            self.show_running_menu(i, ctx);
            return true;
        }
        if let Some(i) = self.recent_hit_at(x, y) {
            self.show_recent_menu(i, ctx);
            return true;
        }
        false
    }

    fn on_middle_click(&mut self, x: f32, y: f32, ctx: &mut Ctx) -> bool {
        if let Some(i) = self.pin_hit_at(x, y) {
            let Some(slot) = self.pins.get(i) else { return false };
            if ctx.cfg.taskbar.middle_close && !slot.windows.is_empty() {
                for h in slot.windows.clone() {
                    winwatch::close(h);
                }
                self.refresh_windows();
            } else {
                pins::launch(&slot.entry);
                ctx.tx.send(AppEvent::CloseIsland);
            }
            return true;
        }
        if let Some(i) = self.running_hit_at(x, y)
            && let Some(row) = self.running.get(i)
        {
            winwatch::close(row.hwnd);
            self.note_close();
            self.refresh_windows();
            return true;
        }
        false
    }

    fn on_double_click(&mut self, x: f32, y: f32, ctx: &mut Ctx) -> bool {
        if let Some(i) = self.tray_hit_at(x, y) {
            self.swallow_tray_up = true;
            self.forward_tray_click(i, TrayClick::Double, ctx);
            return true;
        }
        false
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        let theme = p.theme.clone();
        let accent = theme.accent;
        let dark = wants_dark_menu(&theme);
        let lay = layout(area, self.show_tray);
        self.last_layout = Some(lay);
        self.left_scroll = self.left_scroll.clamp(0.0, self.left_max_scroll(lay.left));
        self.right_scroll = self.right_scroll.clamp(0.0, self.right_max_scroll(lay.right_list));
        if let Some(tr) = lay.tray {
            self.tray_scroll = self.tray_scroll.clamp(0.0, self.tray_max_scroll(tr));
        }
        let tip_text: Option<String> = self
            .hovered_tray
            .and_then(|i| self.tray_icons.get(i))
            .map(|ic| ic.tip.clone())
            .filter(|t| !t.is_empty());
        let strip_tip_rect = lay.tray.and_then(|tray_r| tray_tip_in_strip(tray_r, self.tray_icons.len(), self.tray_scroll));

        // Left pane: multi-column pinned apps with running/active underglow.
        p.push_clip(lay.left);
        if self.pins.is_empty() {
            let st = TextStyle { size: 11.5, color: theme.subtext, align: Align::Center, ..TextStyle::default() };
            p.text(tr("No pinned apps"), lay.left, &st);
        } else {
            let (cols, tile) = pin_grid(lay.left);
            for (i, slot) in self.pins.iter().enumerate() {
                let r = pin_tile_rect(lay.left, i, cols, tile, self.left_scroll);
                if r.y + r.h < lay.left.y || r.y > lay.left.y + lay.left.h {
                    continue;
                }
                Self::draw_underglow(p, r, PIN_RADIUS, slot.active, !slot.windows.is_empty(), 16.0, accent);
                p.light_as(r, PIN_RADIUS);
                let icon_r = RectF { x: r.x + (r.w - PIN_ICON) / 2.0, y: r.y + (r.h - PIN_ICON - 3.0) / 2.0, w: PIN_ICON, h: PIN_ICON };
                match self.pin_bitmaps.get(&slot.entry).and_then(|o| o.as_ref()) {
                    Some(bmp) => p.crisp_image(bmp, icon_r),
                    None => p.icon(GLYPH_APP, icon_r, 17.0, theme.subtext),
                }
                if slot.windows.len() > 1 {
                    let count = slot.windows.len().min(99).to_string();
                    let bst = TextStyle { size: 8.5, weight: 700, color: Rgba(0xFF, 0xFF, 0xFF, 0xFF), align: Align::Center, ..TextStyle::default() };
                    let bw = (p.text_width(&count, &bst) + 5.0).max(BADGE_H);
                    let br = RectF { x: r.x + r.w - bw - 2.0, y: r.y + 2.0, w: bw, h: BADGE_H };
                    p.round_rect(br, BADGE_H / 2.0, BADGE_COLOR);
                    p.text(&count, br, &bst);
                }
                let clipped = clip_rect(r, lay.left);
                if clipped.h > 2.0 {
                    hits.push(HitRegion { rect: clipped, action: Action::Dock(DockAction::LaunchPin(i)), drag: false });
                }
            }
        }
        p.pop_clip();

        // Subtle vertical divider between left and right panes.
        let line_c = Rgba(theme.text.0, theme.text.1, theme.text.2, 0x16);
        p.round_rect(RectF { x: lay.divider_x - 0.5, y: lay.left.y + 2.0, w: 1.0, h: (lay.left.h - 4.0).max(0.0) }, 0.5, line_c);

        // Right header: "Open windows" + Recent toggle chip + Clear button.
        let hst = TextStyle { size: 11.0, weight: 600, color: theme.subtext, ..TextStyle::default() };
        let chip_label = tr("Recent");
        let chip_st = TextStyle {
            size: 10.0,
            weight: 600,
            color: if self.show_recent { accent } else { theme.subtext },
            align: Align::Center,
            ..TextStyle::default()
        };
        let clear_w = if self.show_recent && !self.recent.items.is_empty() { 22.0 } else { 0.0 };
        let chip_w = (p.text_width(chip_label, &chip_st).ceil() + 24.0).min(lay.right_head.w * 0.45).max(52.0);
        let chip_r = RectF {
            x: lay.right_head.x + lay.right_head.w - chip_w - clear_w - if clear_w > 0.0 { 3.0 } else { 0.0 },
            y: lay.right_head.y + (lay.right_head.h - 19.0) / 2.0,
            w: chip_w,
            h: 19.0,
        };
        let title_w = (chip_r.x - lay.right_head.x - 4.0).max(20.0);
        let head_text = if strip_tip_rect.is_none() {
            tip_text.as_deref().unwrap_or_else(|| tr("Open windows"))
        } else {
            tr("Open windows")
        };
        p.text(head_text, RectF { w: title_w, ..lay.right_head }, &hst);

        let chip_bg = if self.show_recent {
            Rgba(accent.0, accent.1, accent.2, 0x26)
        } else {
            Rgba(theme.text.0, theme.text.1, theme.text.2, 0x0E)
        };
        p.round_rect(chip_r, 9.5, chip_bg);
        p.icon(GLYPH_RECENT, RectF { x: chip_r.x + 4.0, y: chip_r.y, w: 13.0, h: chip_r.h }, 9.5, chip_st.color);
        p.text(chip_label, RectF { x: chip_r.x + 17.0, y: chip_r.y, w: (chip_r.w - 21.0).max(10.0), h: chip_r.h }, &chip_st);
        hits.push(HitRegion { rect: chip_r, action: Action::Dock(DockAction::ToggleRecent), drag: false });

        if clear_w > 0.0 {
            let cr = RectF {
                x: lay.right_head.x + lay.right_head.w - 19.0,
                y: lay.right_head.y + (lay.right_head.h - 19.0) / 2.0,
                w: 19.0,
                h: 19.0,
            };
            p.round_rect(cr, 6.0, Rgba(theme.text.0, theme.text.1, theme.text.2, 0x0A));
            p.icon(GLYPH_TRASH, cr, 10.0, theme.subtext);
            hits.push(HitRegion { rect: cr, action: Action::Dock(DockAction::ClearRecent), drag: false });
        }

        // Right list: unpinned running windows + optional Recent section.
        let list = lay.right_list;
        p.push_clip(list);
        let mut cy = list.y - self.right_scroll;
        if self.running.is_empty() && (!self.show_recent || self.visible_recent_keys.is_empty()) {
            let st = TextStyle { size: 11.5, color: theme.subtext, align: Align::Center, ..TextStyle::default() };
            p.text(tr("No open windows"), list, &st);
        } else {
            for row in &self.running {
                let r = RectF { x: list.x, y: cy, w: list.w, h: RUN_ROW_H };
                if r.y + r.h >= list.y && r.y <= list.y + list.h {
                    Self::draw_underglow(p, r, ROW_RADIUS, row.active, true, 18.0, accent);
                    p.light_as(r, ROW_RADIUS);
                    let icon_r = RectF { x: r.x + 7.0, y: r.y + (r.h - ROW_ICON - 2.0) / 2.0, w: ROW_ICON, h: ROW_ICON };
                    let key = running_icon_key(row);
                    match self.run_bitmaps.get(&key).and_then(|o| o.as_ref()) {
                        Some(bmp) => p.crisp_image(bmp, icon_r),
                        None => p.icon(GLYPH_APP, icon_r, 13.0, theme.subtext),
                    }
                    let text_c = if row.active {
                        theme.text
                    } else if row.minimised {
                        theme.subtext
                    } else {
                        Rgba(theme.text.0, theme.text.1, theme.text.2, 0xD8)
                    };
                    let tst = TextStyle { size: 11.5, weight: if row.active { 600 } else { 400 }, color: text_c, ..TextStyle::default() };
                    let title_r = RectF { x: r.x + 30.0, y: r.y, w: (r.w - 30.0 - CLOSE_W - 2.0).max(10.0), h: r.h - 2.0 };
                    p.text(&row.title, title_r, &tst);
                    let close_r = RectF { x: r.x + r.w - CLOSE_W - 2.0, y: r.y + 3.0, w: CLOSE_W, h: r.h - 8.0 };
                    p.icon(GLYPH_CLOSE, close_r, 9.0, Rgba(theme.subtext.0, theme.subtext.1, theme.subtext.2, 0xAA));
                    let row_hit = clip_rect(RectF { w: (r.w - CLOSE_W - 2.0).max(10.0), ..r }, list);
                    if row_hit.h > 2.0 {
                        hits.push(HitRegion { rect: row_hit, action: Action::Dock(DockAction::ActivateWindow(row.hwnd)), drag: false });
                    }
                    let close_hit = clip_rect(close_r, list);
                    if close_hit.h > 2.0 {
                        hits.push(HitRegion { rect: close_hit, action: Action::Dock(DockAction::CloseWindow(row.hwnd)), drag: false });
                    }
                }
                cy += RUN_ROW_H + ROW_GAP;
            }

            if self.show_recent && !self.visible_recent_keys.is_empty() {
                if !self.running.is_empty() {
                    cy += 2.0;
                    p.round_rect(RectF { x: list.x + 2.0, y: cy, w: (list.w - 4.0).max(0.0), h: 1.0 }, 0.5, line_c);
                    cy += 4.0;
                }
                let sub = TextStyle { size: 10.0, weight: 600, color: theme.subtext, ..TextStyle::default() };
                p.text(tr("Recent"), RectF { x: list.x + 4.0, y: cy, w: list.w - 8.0, h: 16.0 }, &sub);
                cy += 18.0;
                let keys = self.visible_recent_keys.clone();
                for (i, key) in keys.iter().enumerate() {
                    let Some(entry) = self.recent.items.iter().find(|r| &r.key == key) else { continue };
                    let r = RectF { x: list.x, y: cy, w: list.w, h: RECENT_ROW_H };
                    if r.y + r.h >= list.y && r.y <= list.y + list.h {
                        p.round_rect(r, 7.0, Rgba(theme.text.0, theme.text.1, theme.text.2, 0x05));
                        p.light_as(r, 7.0);
                        let icon_r = RectF { x: r.x + 7.0, y: r.y + (r.h - RECENT_ICON) / 2.0, w: RECENT_ICON, h: RECENT_ICON };
                        match self.recent_bitmaps.get(key).and_then(|o| o.as_ref()) {
                            Some(bmp) => p.crisp_image(bmp, icon_r),
                            None => p.icon(GLYPH_APP, icon_r, 11.5, theme.subtext),
                        }
                        let rst = TextStyle { size: 11.0, color: theme.subtext, ..TextStyle::default() };
                        p.text(&entry.name, RectF { x: r.x + 28.0, y: r.y, w: (r.w - 28.0 - CLOSE_W).max(10.0), h: r.h }, &rst);
                        let rm_r = RectF { x: r.x + r.w - CLOSE_W - 1.0, y: r.y + 3.0, w: CLOSE_W - 2.0, h: r.h - 6.0 };
                        p.icon(GLYPH_CLOSE, rm_r, 8.5, Rgba(theme.subtext.0, theme.subtext.1, theme.subtext.2, 0x80));
                        let row_hit = clip_rect(RectF { w: (r.w - CLOSE_W - 1.0).max(10.0), ..r }, list);
                        if row_hit.h > 2.0 {
                            hits.push(HitRegion { rect: row_hit, action: Action::Dock(DockAction::LaunchRecent(i)), drag: false });
                        }
                        let rm_hit = clip_rect(rm_r, list);
                        if rm_hit.h > 2.0 {
                            hits.push(HitRegion { rect: rm_hit, action: Action::Dock(DockAction::RemoveRecent(i)), drag: false });
                        }
                    }
                    cy += RECENT_ROW_H + ROW_GAP;
                }
            }
        }
        p.pop_clip();

        // Bottom slim horizontal system tray strip.
        if let (Some(line_y), Some(tray_r)) = (lay.tray_line_y, lay.tray) {
            p.round_rect(RectF { x: area.x, y: line_y, w: area.w, h: 1.0 }, 0.5, line_c);
            let scale = self.last_scale;
            if self.tray_icons.is_empty() {
                let st = TextStyle { size: 10.5, color: theme.subtext, ..TextStyle::default() };
                p.text(tr("No tray icons"), RectF { x: tray_r.x + 4.0, y: tray_r.y, w: tray_r.w - 8.0, h: tray_r.h }, &st);
            } else {
                // Always clip tray icons to the full strip width so hovering
                // never hides or jitters icons near the right edge.
                p.push_clip(tray_r);
                let icons_snapshot = self.tray_icons.clone();
                for (i, ic) in icons_snapshot.iter().enumerate() {
                    let slot_r = RectF {
                        x: tray_r.x + i as f32 * (TRAY_SLOT + TRAY_GAP) - self.tray_scroll,
                        y: tray_r.y + (tray_r.h - TRAY_SLOT) / 2.0,
                        w: TRAY_SLOT,
                        h: TRAY_SLOT,
                    };
                    if slot_r.x + slot_r.w < tray_r.x || slot_r.x > tray_r.x + tray_r.w {
                        continue;
                    }
                    if self.hovered_tray == Some(i) {
                        p.round_rect(slot_r, 6.0, Rgba(theme.text.0, theme.text.1, theme.text.2, 0x1A));
                    }
                    let ir = RectF {
                        x: slot_r.x + (slot_r.w - TRAY_ICON) / 2.0,
                        y: slot_r.y + (slot_r.h - TRAY_ICON) / 2.0,
                        w: TRAY_ICON,
                        h: TRAY_ICON,
                    };
                    if let Some(bmp) = self.cached_tray_bitmap(ic, scale, dark) {
                        p.crisp_image(&bmp, ir);
                    } else {
                        p.icon(GLYPH_APP, ir, 12.0, theme.subtext);
                    }
                    let clipped = clip_rect(slot_r, tray_r);
                    if clipped.w > 2.0 {
                        hits.push(HitRegion { rect: clipped, action: Action::Dock(DockAction::TrayClick(i)), drag: false });
                    }
                }
                p.pop_clip();
                if let (Some(tip), Some(tip_r)) = (tip_text.as_deref(), strip_tip_rect) {
                    let tst = TextStyle { size: 10.0, color: theme.subtext, align: Align::Right, ..TextStyle::default() };
                    p.text(tip, tip_r, &tst);
                }
            }
        }
    }
}

fn clip_rect(a: RectF, b: RectF) -> RectF {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = (a.x + a.w).min(b.x + b.w);
    let bottom = (a.y + a.h).min(b.y + b.h);
    RectF { x: left, y: top, w: (right - left).max(0.0), h: (bottom - top).max(0.0) }
}

fn running_icon_key(row: &RunningRow) -> String {
    if !row.exe.is_empty() {
        format!("run:{}", row.exe.to_lowercase())
    } else if let Some(id) = &row.aumid {
        format!("run:{id}")
    } else {
        format!("run:{}", row.hwnd)
    }
}

fn pin_label(entry: &str, keys: &PinKeys) -> String {
    if let Some(n) = icons::shell_name(entry) {
        return n;
    }
    if let PinTarget::Path(p) = pins::pin_target(entry)
        && let Some(stem) = Path::new(&p).file_stem()
    {
        return stem.to_string_lossy().into_owned();
    }
    if let Some(exe) = &keys.exe
        && let Some(stem) = Path::new(exe).file_stem()
    {
        return stem.to_string_lossy().into_owned();
    }
    entry.to_string()
}

fn window_fallback_name(w: &TaskWindow) -> String {
    if !w.exe.is_empty()
        && let Some(stem) = Path::new(&w.exe).file_stem()
    {
        return stem.to_string_lossy().into_owned();
    }
    w.aumid.clone().unwrap_or_default()
}

fn cursor_pos() -> (i32, i32) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    (pt.x, pt.y)
}

fn popup_menu(hwnd: HWND, items: &[(u32, &str)], dark: bool) -> Option<u32> {
    theme_menus(dark);
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for &(id, label) in items {
            if id == 0 {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            } else {
                let _ = AppendMenuW(menu, MF_STRING, id as usize, &HSTRING::from(label));
            }
        }
        let (x, y) = cursor_pos();
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, x, y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        (cmd.0 != 0).then_some(cmd.0 as u32)
    }
}

fn end_window_process(hwnd: isize, exe: &str) {
    if exe.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe")) {
        winwatch::close(hwnd);
        return;
    }
    let (pid, _) = winwatch::process_of(HWND(hwnd as *mut _));
    if pid == 0 || pid == std::process::id() {
        return;
    }
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            if let Err(e) = TerminateProcess(h, 1) {
                log::debug(&format!("dock panel: end task failed: {e}"));
            }
            let _ = CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recent(key: &str, exe: &str, target: &str) -> RecentEntry {
        RecentEntry {
            key: key.into(),
            name: key.into(),
            target: target.into(),
            exe: exe.into(),
            relaunch_file: None,
            relaunch_args: None,
        }
    }

    fn tw(hwnd: isize, exe: &str, aumid: Option<&str>) -> TaskWindow {
        TaskWindow { hwnd, title: format!("win{hwnd}"), aumid: aumid.map(String::from), exe: exe.into() }
    }

    #[test]
    fn dock_recent_dedupes_caps_removes_clears_and_persists() {
        let file = kept::test_file("dock-recent");
        let mut r = DockRecent::load(file.clone());
        for i in 0..15 {
            r.add(recent(&format!("app{i}"), &format!("C:\\app{i}.exe"), &format!("C:\\app{i}.exe")));
        }
        assert_eq!(r.items.len(), MAX_RECENT);
        assert_eq!(r.items[0].key, "app14");
        // Re-adding an existing key bumps it to the top once.
        r.add(recent("APP10", "C:\\app10.exe", "C:\\app10.exe"));
        assert_eq!(r.items.len(), MAX_RECENT);
        assert_eq!(r.items[0].key, "APP10");
        assert_eq!(r.items.iter().filter(|e| e.key.eq_ignore_ascii_case("app10")).count(), 1);

        let loaded = DockRecent::load(file.clone());
        assert_eq!(loaded.items, r.items);

        r.remove_key("app10");
        assert!(!r.items.iter().any(|e| e.key.eq_ignore_ascii_case("app10")));
        r.clear();
        assert!(r.items.is_empty());
        assert!(DockRecent::load(file.clone()).items.is_empty());
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn partition_splits_pinned_and_unpinned_windows() {
        let pins = vec![
            PinKeys { aumid: Some("App.One".into()), exe: Some("C:\\one.exe".into()) },
            PinKeys { aumid: None, exe: Some("C:\\two.exe".into()) },
        ];
        let wins = vec![
            tw(1, "C:\\one.exe", Some("App.One")),
            tw(2, "C:\\two.exe", None),
            tw(3, "C:\\three.exe", None),
            tw(4, "C:\\one.exe", Some("App.One")),
        ];
        let (by_pin, unpinned) = partition_windows(&wins, &pins);
        assert_eq!(by_pin, vec![vec![1, 4], vec![2]]);
        assert_eq!(unpinned.iter().map(|w| w.hwnd).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn visible_recent_excludes_pinned_and_currently_running_apps() {
        let pins = vec![PinKeys { aumid: None, exe: Some("C:\\pinned.exe".into()) }];
        let running = vec![tw(1, "C:\\open.exe", Some("Open.Id"))];
        let items = vec![
            recent("pinned", "C:\\pinned.exe", "C:\\pinned.exe"),
            recent("open", "C:\\open.exe", "C:\\open.exe"),
            recent("open-aumid", "", "shell:AppsFolder\\Open.Id"),
            recent("closed", "C:\\closed.exe", "C:\\closed.exe"),
        ];
        let vis = visible_recent(&items, &pins, &running);
        assert_eq!(vis.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), vec!["closed"]);
    }

    #[test]
    fn layout_allocates_split_panes_and_optional_tray_strip() {
        let area = RectF { x: 16.0, y: 46.0, w: 528.0, h: 198.0 };
        let with_tray = layout(area, true);
        let tray = with_tray.tray.expect("tray strip");
        assert_eq!(tray.h, TRAY_STRIP_H);
        assert!(with_tray.tray_line_y.is_some());
        assert!(with_tray.left.w > with_tray.right_list.w);
        assert!(with_tray.divider_x > with_tray.left.x + with_tray.left.w);
        assert!(with_tray.right_head.x > with_tray.divider_x);
        assert!(with_tray.left.y + with_tray.left.h < with_tray.tray_line_y.unwrap());

        let no_tray = layout(area, false);
        assert!(no_tray.tray.is_none() && no_tray.tray_line_y.is_none());
        assert_eq!(no_tray.left.h, area.h);

        let (cols, tile) = pin_grid(with_tray.left);
        assert!(cols >= 3 && tile >= 28.0);
        let r0 = pin_tile_rect(with_tray.left, 0, cols, tile, 0.0);
        let r1 = pin_tile_rect(with_tray.left, cols, cols, tile, 0.0);
        assert!((r1.y - (r0.y + tile + PIN_GAP)).abs() < 0.01);
    }

    #[test]
    fn next_pin_window_brings_top_window_when_inactive_and_cycles_when_active() {
        let wins = [10, 20, 30];
        assert_eq!(next_pin_window(&[], false, None, 0), None);
        assert_eq!(next_pin_window(&wins, false, Some(99), 2), Some((10, 0)));
        assert_eq!(next_pin_window(&wins, true, Some(10), 0), Some((20, 1)));
        assert_eq!(next_pin_window(&wins, true, Some(30), 2), Some((10, 0)));
        assert_eq!(next_pin_window(&wins, true, None, 1), Some((30, 2)));
    }

    #[test]
    fn tray_tip_only_uses_strip_when_icons_leave_space() {
        let strip = RectF { x: 16.0, y: 200.0, w: 528.0, h: TRAY_STRIP_H };
        let few = tray_tip_in_strip(strip, 4, 0.0).expect("space for tooltip");
        let fourth_end = strip.x + 4.0 * TRAY_SLOT + 3.0 * TRAY_GAP;
        assert!(few.x > fourth_end);
        assert!(few.w >= TRAY_TIP_MIN_W);
        assert!((few.x + few.w - (strip.x + strip.w)).abs() < 0.01);

        assert!(tray_tip_in_strip(strip, 0, 0.0).is_none());
        // Enough icons to fill the strip leaves no room, so tooltip moves to header.
        assert!(tray_tip_in_strip(strip, 18, 0.0).is_none());
    }
}
