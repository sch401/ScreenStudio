#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod audio;
use eframe::egui::{self, Align2, Color32, FontId, RichText, Sense, Stroke, Vec2};
use media::{cmd, stamp};
use recording::{Action, Phase, Recorder};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(k: i32) -> i16;
    fn GetSystemMetrics(k: i32) -> i32;
    fn GetForegroundWindow() -> isize;
    fn GetWindowTextW(h: isize, s: *mut u16, n: i32) -> i32;
}

const MIC_HOST_NOTICE: &str = "麦克风不可用 · 当前仍为 Outlook 身份，请用 Windows 资源管理器打开";
const MIC_DENIED: &str = "麦克风访问被拒绝，请检查 Windows 的麦克风隐私设置";

// An unpackaged EXE can inherit its launcher's package identity. Check this
// process, not the names of other applications that happen to be running.
fn outlook_context() -> bool {
    static OUTLOOK: OnceLock<bool> = OnceLock::new();
    *OUTLOOK.get_or_init(|| {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentPackageFamilyName(length: *mut u32, name: *mut u16) -> i32;
        }
        let mut name = [0u16; 128];
        let mut len = name.len() as u32;
        let status = unsafe { GetCurrentPackageFamilyName(&mut len, name.as_mut_ptr()) };
        status == 0
            && String::from_utf16_lossy(&name[..len as usize - 1])
                .eq_ignore_ascii_case("Microsoft.OutlookForWindows_8wekyb3d8bbwe")
    })
}

fn app_dir() -> &'static Path {
    static BASE: OnceLock<PathBuf> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut path = std::env::current_exe().expect("无法定位程序");
        path.pop();
        if path.parent().and_then(Path::file_name) == Some("target".as_ref()) {
            let root = path.parent().unwrap().parent().unwrap();
            if root.join("Cargo.toml").is_file() {
                return root.to_owned();
            }
        }
        path
    })
}

mod desktop {
    use super::*;
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct MonitorInfo {
        size: u32,
        bounds: Rect,
        work: Rect,
        flags: u32,
        device: [u16; 32],
    }
    #[derive(Clone, Debug)]
    pub struct Monitor {
        pub name: String,
        pub rect: [i32; 4],
        pub primary: bool,
    }
    #[link(name = "user32")]
    extern "system" {
        fn EnumDisplayMonitors(
            dc: isize,
            r: *const Rect,
            cb: unsafe extern "system" fn(isize, isize, *mut Rect, isize) -> i32,
            param: isize,
        ) -> i32;
        fn GetMonitorInfoW(handle: isize, info: *mut MonitorInfo) -> i32;
        fn EnumWindows(cb: unsafe extern "system" fn(isize, isize) -> i32, param: isize) -> i32;
        fn IsWindowVisible(handle: isize) -> i32;
        fn GetWindowThreadProcessId(handle: isize, pid: *mut u32) -> u32;

        fn GetCursorPos(pos: *mut Point) -> i32;
        fn GetClientRect(handle: isize, rect: *mut Rect) -> i32;

        fn WindowFromPoint(point: Point) -> isize;
        fn GetAncestor(handle: isize, flags: u32) -> isize;
    }
    pub fn monitors() -> Vec<Monitor> {
        unsafe extern "system" fn collect(h: isize, _dc: isize, _r: *mut Rect, data: isize) -> i32 {
            let mut m = MonitorInfo {
                size: std::mem::size_of::<MonitorInfo>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(h, &mut m) != 0 {
                let name = String::from_utf16_lossy(&m.device)
                    .trim_end_matches('\0')
                    .to_owned();
                let r = m.bounds;
                (*(data as *mut Vec<Monitor>)).push(Monitor {
                    name,
                    rect: [r.left, r.top, r.right - r.left, r.bottom - r.top],
                    primary: m.flags & 1 != 0,
                });
            }
            1
        }
        let mut all = Vec::new();
        unsafe {
            EnumDisplayMonitors(0, std::ptr::null(), collect, &mut all as *mut _ as isize);
        }
        all
    }
    pub fn scale_at([x, y, w, h]: [i32; 4], fallback: f32) -> f32 {
        #[link(name = "user32")]
        extern "system" {
            fn MonitorFromPoint(pos: Point, flags: u32) -> isize;
        }
        #[link(name = "shcore")]
        extern "system" {
            fn GetDpiForMonitor(h: isize, kind: i32, x: *mut u32, y: *mut u32) -> i32;
        }
        let (mut dx, mut dy) = (0, 0);
        let dpi = unsafe {
            let monitor = MonitorFromPoint(
                Point {
                    x: x + w / 2,
                    y: y + h / 2,
                },
                2,
            );
            GetDpiForMonitor(monitor, 0, &mut dx, &mut dy)
        };
        if dpi == 0 && dx > 0 {
            dx as f32 / 96.
        } else {
            fallback
        }
    }
    pub fn screen(name: &str) -> Result<[i32; 4], String> {
        match name {
            "" => Ok(unsafe { [0, 0, GetSystemMetrics(0), GetSystemMetrics(1)] }),
            "*" => Ok(unsafe {
                [
                    GetSystemMetrics(76),
                    GetSystemMetrics(77),
                    GetSystemMetrics(78),
                    GetSystemMetrics(79),
                ]
            }),
            _ => monitors()
                .into_iter()
                .find(|m| m.name == name)
                .map(|m| m.rect)
                .ok_or("所选显示器已断开，请重新选择".into()),
        }
    }
    pub fn title(hwnd: isize) -> String {
        let mut text = [0u16; 1024];
        let n = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), 1024) };
        String::from_utf16_lossy(&text[..n.max(0) as usize])
    }
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetWindowAttribute(h: isize, attribute: u32, value: *mut i32, size: u32) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn IsIconic(h: isize) -> i32;
        fn GetWindowRect(h: isize, r: *mut Rect) -> i32;
        fn ClientToScreen(h: isize, p: *mut Point) -> i32;
    }
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    pub struct WindowId {
        pub hwnd: isize,
        pub pid: u32,
    }
    #[derive(Debug, Clone)]
    pub struct Target {
        pub id: WindowId,
        pub title: String,
        pub outer: [i32; 4],
        pub client: [i32; 4],
    }
    pub fn contains([x, y, w, h]: [i32; 4], [px, py]: [i32; 2]) -> bool {
        px >= x && px < x + w && py >= y && py < y + h
    }
    pub fn client_rect(id: WindowId) -> Option<[i32; 4]> {
        let mut pid = 0;
        let mut client = Rect::default();
        let mut pos = Point::default();
        unsafe {
            GetWindowThreadProcessId(id.hwnd, &mut pid);
            if pid != id.pid
                || IsWindowVisible(id.hwnd) == 0
                || IsIconic(id.hwnd) != 0
                || GetClientRect(id.hwnd, &mut client) == 0
                || ClientToScreen(id.hwnd, &mut pos) == 0
                || client.right < 2
                || client.bottom < 2
            {
                return None;
            }
        }
        Some([pos.x, pos.y, client.right, client.bottom])
    }
    pub fn window(h: isize) -> Option<Target> {
        let mut pid = 0;
        let mut r = Rect::default();
        unsafe {
            GetWindowThreadProcessId(h, &mut pid);
            if pid == 0 || pid == std::process::id() || IsWindowVisible(h) == 0 || IsIconic(h) != 0
            {
                return None;
            }
            let mut cloaked = 0;
            DwmGetWindowAttribute(h, 14, &mut cloaked, 4);
            if cloaked != 0 || GetWindowRect(h, &mut r) == 0 {
                return None;
            }
        }
        let title = title(h);
        if title.trim().is_empty() || title == "Program Manager" {
            return None;
        }
        let id = WindowId { hwnd: h, pid };
        Some(Target {
            id,
            title,
            outer: [r.left, r.top, r.right - r.left, r.bottom - r.top],
            client: client_rect(id)?,
        })
    }
    pub fn windows() -> Vec<Target> {
        // EnumWindows preserves stacking order, including windows sharing the same title.
        unsafe extern "system" fn collect(h: isize, data: isize) -> i32 {
            if let Some(t) = window(h) {
                (*(data as *mut Vec<Target>)).push(t);
            }
            1
        }
        let mut result = Vec::new();
        unsafe {
            EnumWindows(collect, &mut result as *mut _ as isize);
        }
        result
    }
    pub fn matching(windows: &[Target], name: &str) -> Result<Target, String> {
        let mut found = windows.iter().filter(|t| t.title == name);
        let t = found.next().ok_or("窗口已关闭或最小化，请重新选择")?;
        if found.next().is_some() {
            return Err("有多个同名窗口，请点选要录制的窗口".into());
        }
        Ok(t.clone())
    }
    pub fn bounds(client: [i32; 4], crop: Option<[i32; 4]>) -> Option<[i32; 4]> {
        let [x, y, w, h] = client;
        if let Some([left, top, cw, ch]) = crop {
            if left < 0
                || top < 0
                || cw < 2
                || ch < 2
                || left.saturating_add(cw) > w
                || top.saturating_add(ch) > h
            {
                return None;
            }
            Some([x + left, y + top, cw, ch])
        } else {
            Some(client)
        }
    }
    pub fn click_area(s: &Settings) -> Option<[i32; 4]> {
        match s.mode {
            0 if s.follows() => follow::area(s.follow_size),
            0 => Some(s.rect),
            1 => screen(&s.monitor).ok(),
            2 => unsafe {
                let id = s.window_id?;
                let mut pt = Point::default();
                if GetCursorPos(&mut pt) == 0 || GetAncestor(WindowFromPoint(pt), 2) != id.hwnd {
                    return None;
                }
                bounds(client_rect(id)?, s.window_crop)
            },
            _ => None,
        }
    }
    pub fn mouse_pos() -> Option<[i32; 2]> {
        let mut pt = Point::default();
        (unsafe { GetCursorPos(&mut pt) } != 0).then_some([pt.x, pt.y])
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Hotkey {
    enabled: bool,
    number: u8,
    shift: bool,
    ctrl: bool,
    alt: bool,
}
impl Hotkey {
    fn new(number: u8, shift: bool) -> Self {
        Self {
            number,
            shift,
            ctrl: false,
            alt: false,
            enabled: true,
        }
    }
    fn label(self) -> String {
        if !self.enabled {
            return "关闭".into();
        }
        format!(
            "{}{}{}{}",
            if self.ctrl { "Ctrl+" } else { "" },
            if self.alt { "Alt+" } else { "" },
            if self.shift { "Shift+" } else { "" },
            KEYS[self.number as usize - 1]
        )
    }
}

const KEY_NAMES: [&str; 6] = [
    "录制 / 停止",
    "暂停 / 继续",
    "截图",
    "扬声器静音",
    "麦克风静音",
    "框选录制区域",
];
const KEYS: [&str; 18] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "S", "M", "F", "D",
    "H", "R",
];
fn key_defaults() -> [Hotkey; 6] {
    let extra = |n, shift| Hotkey {
        enabled: true,
        number: n,
        shift,
        ctrl: true,
        alt: !shift,
    };
    [
        Hotkey::new(12, false),
        Hotkey::new(12, true),
        Hotkey::new(11, false),
        extra(13, false),
        extra(14, false),
        extra(15, true),
    ]
}

mod shell {
    use super::*;
    use windows::{
        core::{w, Interface, HSTRING},
        Win32::{
            Foundation::HWND,
            System::Com::*,
            UI::{Shell::*, WindowsAndMessaging::*},
        },
    };
    pub const DESKTOP_OPEN: &str = "--desktop-open";

    fn desktop_shell() -> windows_core::Result<IShellDispatch2> {
        use windows_core::VARIANT;
        unsafe {
            let windows: IShellWindows =
                CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
            let mut hwnd = 0;
            let desktop = windows.FindWindowSW(
                &VARIANT::from(CSIDL_DESKTOP as i32),
                &VARIANT::default(),
                SWC_DESKTOP,
                &mut hwnd,
                SWFO_NEEDDISPATCH,
            )?;
            let view: IShellFolderViewDual = desktop.cast::<IWebBrowser2>()?.Document()?.cast()?;
            view.Application()?.cast()
        }
    }

    // The real desktop shell starts our own executable as a normal desktop app.
    // No caller-provided path, verb or arguments are forwarded.
    pub fn open_on_desktop() -> Result<(), String> {
        use windows_core::{BSTR, VARIANT};
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let file = BSTR::from(exe.to_string_lossy().as_ref());
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .map_err(|e| e.to_string())?;
            let result = desktop_shell().and_then(|shell| {
                shell.ShellExecute(
                    &file,
                    &VARIANT::from(DESKTOP_OPEN),
                    &VARIANT::default(),
                    &VARIANT::from("open"),
                    &VARIANT::from(SW_SHOWNORMAL.0),
                )
            });
            CoUninitialize();
            result.map_err(|e| e.to_string())
        }
    }

    pub const TRAY: u32 = WM_APP + 108;
    pub struct Tray(NOTIFYICONDATAW);
    impl Tray {
        pub fn create() -> Option<Self> {
            unsafe {
                #[link(name = "kernel32")]
                extern "system" {
                    fn GetModuleHandleW(filename: *const u16) -> *mut std::ffi::c_void;
                }
                let instance =
                    windows::Win32::Foundation::HINSTANCE(GetModuleHandleW(std::ptr::null()));
                let icon = LoadIconW(instance, windows_core::PCWSTR(101usize as *const u16))
                    .or_else(|_| LoadIconW(None, IDI_APPLICATION))
                    .ok()?;
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("Screen Studio"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    None,
                    None,
                    None,
                )
                .ok()?;
                let mut data = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                    uCallbackMessage: TRAY,
                    hIcon: icon,
                    ..Default::default()
                };
                for (dest, c) in data
                    .szTip
                    .iter_mut()
                    .zip("Screen Studio · 点击显示主窗口".encode_utf16())
                {
                    *dest = c;
                }
                if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                    Some(Self(data))
                } else {
                    let _ = DestroyWindow(hwnd);
                    None
                }
            }
        }
    }
    impl Drop for Tray {
        fn drop(&mut self) {
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.0);
                let _ = DestroyWindow(self.0.hWnd);
            }
        }
    }
    pub fn hide_to_tray(target: &AtomicU64) -> bool {
        unsafe {
            let h = HWND(controls::GetActiveWindow() as *mut _);
            if h == HWND::default() {
                return false;
            }
            target.store(h.0 as u64, Ordering::Relaxed);
            let _ = ShowWindow(h, SW_HIDE);
            true
        }
    }
    pub fn restore(target: &AtomicU64) {
        unsafe {
            let h = HWND(target.load(Ordering::Relaxed) as *mut _);
            if h != HWND::default() {
                let _ = ShowWindowAsync(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
            }
        }
    }
    fn known_folder(id: &windows_core::GUID) -> Result<PathBuf, String> {
        unsafe {
            let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).map_err(|e| e.to_string())?;
            let path = raw.to_string();
            CoTaskMemFree(Some(raw.0.cast()));
            path.map(PathBuf::from).map_err(|e| e.to_string())
        }
    }
    pub fn default_output() -> String {
        let documents = known_folder(&FOLDERID_Documents).unwrap_or_else(|_| {
            PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Documents")
        });
        documents.join("ScreenStudio").display().to_string()
    }
    fn shortcut() -> Result<PathBuf, String> {
        Ok(known_folder(&FOLDERID_Startup)?.join("Screen Studio.lnk"))
    }
    pub fn login_enabled() -> bool {
        shortcut().is_ok_and(|p| p.is_file())
    }
    // Called only after the user explicitly changes this option and confirms in Settings.
    pub fn login(open: bool) -> Result<(), String> {
        let path = shortcut()?;
        if !open {
            return fs::remove_file(path).map_err(|e| e.to_string());
        }
        if path.exists() {
            return Err("启动目录已存在同名快捷方式".into());
        }
        let path = HSTRING::from(path.as_os_str());
        let exe = HSTRING::from(
            std::env::current_exe()
                .map_err(|e| e.to_string())?
                .as_os_str(),
        );
        let _apartment = audio::Apartment::enter()?;
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| e.to_string())?;
            link.SetPath(&exe).map_err(|e| e.to_string())?;
            link.SetArguments(w!("--from-login"))
                .map_err(|e| e.to_string())?;
            let persist: IPersistFile = link.cast().map_err(|e| e.to_string())?;
            persist.Save(&path, true).map_err(|e| e.to_string())
        }
    }
}

mod controls {
    use super::*;
    #[repr(C)]
    #[derive(Default)]
    struct Message {
        window: isize,
        message: u32,
        id: usize,
        param: isize,
        time: u32,
        pt: [i32; 2],
        reserved: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn RegisterHotKey(h: isize, id: i32, modifiers: u32, key: u32) -> i32;
        fn UnregisterHotKey(h: isize, id: i32) -> i32;
        fn PeekMessageW(msg: *mut Message, h: isize, lo: u32, hi: u32, flags: u32) -> i32;
        fn GetLastInputInfo(info: *mut [u32; 2]) -> i32;
        fn SetWindowDisplayAffinity(hwnd: isize, affinity: u32) -> i32;
        pub(super) fn GetActiveWindow() -> isize;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount() -> u32;
    }
    #[link(name = "winmm")]
    extern "system" {
        fn PlaySoundW(data: *const u8, module: isize, flags: u32) -> i32;
    }
    pub fn idle() -> u32 {
        let mut info = [8, 0];
        unsafe {
            if GetLastInputInfo(&mut info) == 0 {
                0
            } else {
                GetTickCount().wrapping_sub(info[1]) / 1000
            }
        }
    }
    pub fn exclude(on: bool) -> bool {
        unsafe {
            let h = GetActiveWindow();
            h != 0 && SetWindowDisplayAffinity(h, if on { 0x11 } else { 0 }) != 0
        }
    }
    pub fn shutter() {
        static SOUND: OnceLock<Vec<u8>> = OnceLock::new();
        let bytes = SOUND.get_or_init(|| {
            let mut bytes = Vec::from(*b"RIFF");
            let n = 3308u32;
            bytes.extend((36 + n * 2).to_le_bytes());
            bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
            bytes.extend(22050u32.to_le_bytes());
            bytes.extend(44100u32.to_le_bytes());
            bytes.extend(b"\x02\0\x10\0data");
            bytes.extend((2 * n).to_le_bytes());
            let mut x = 17u32;
            for i in 0..n {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let env = (-((i % 1654) as f32) / 260.).exp();
                bytes.extend((((x >> 16) as i16 as f32 * env * 0.22) as i16).to_le_bytes());
            }
            bytes
        });
        unsafe {
            PlaySoundW(bytes.as_ptr(), 0, 0x7);
        }
    }

    pub enum Event {
        Run(usize),
        Conflict(Vec<usize>),
        Tray(bool),
        Restore,
    }
    pub struct Shortcuts {
        pub window: Arc<AtomicU64>,
        tx: mpsc::Sender<[Hotkey; 6]>,
        pub rx: mpsc::Receiver<Event>,
        active: [Hotkey; 6],
    }
    impl Shortcuts {
        pub fn start(ctx: egui::Context, keys: [Hotkey; 6]) -> Self {
            let (tx, configs) = mpsc::channel::<[Hotkey; 6]>();
            let (out, rx) = mpsc::channel();
            let window = Arc::new(AtomicU64::new(0));
            let handle = window.clone();
            thread::spawn(move || unsafe {
                let tray = shell::Tray::create();
                let _ = out.send(Event::Tray(tray.is_some()));
                let mut registered = Vec::new();
                let mut msg = Message::default();
                let mut configured = keys;
                let mut conflicts: Vec<usize> = Vec::new();
                let mut retry = Instant::now();
                loop {
                    let changed = match configs.recv_timeout(Duration::from_millis(28)) {
                        Ok(next) => {
                            for id in registered.drain(..) {
                                UnregisterHotKey(0, id);
                            }
                            configured = next;
                            true
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => false,
                    };
                    // Retry only shortcuts owned by another app; leave active bindings intact.
                    if changed || !conflicts.is_empty() && retry.elapsed() >= Duration::from_secs(2)
                    {
                        let mut conflict = Vec::new();
                        for (i, key) in configured.iter().enumerate().filter(|(_, k)| k.enabled) {
                            if registered.contains(&(i as i32 + 1)) {
                                continue;
                            }
                            let code = if key.number <= 12 {
                                0x6f + key.number as u32
                            } else {
                                KEYS[key.number as usize - 1].as_bytes()[0] as u32
                            };
                            let modifiers = 0x4000
                                | key.alt as u32
                                | (key.ctrl as u32) << 1
                                | (key.shift as u32) << 2;
                            if RegisterHotKey(0, i as i32 + 1, modifiers, code) != 0 {
                                registered.push(i as i32 + 1);
                            } else {
                                conflict.push(i);
                            }
                        }
                        retry = Instant::now();
                        if changed || conflict != conflicts {
                            conflicts = conflict;
                            let _ = out.send(Event::Conflict(conflicts.clone()));
                            ctx.request_repaint();
                        }
                    }
                    while PeekMessageW(&mut msg, 0, shell::TRAY, shell::TRAY, 1) != 0 {
                        if matches!(msg.param, 0x202 | 0x205) {
                            shell::restore(&handle);
                            let _ = out.send(Event::Restore);
                            ctx.request_repaint();
                        }
                    }
                    while PeekMessageW(&mut msg, 0, 0x0312, 0x0312, 1) != 0 {
                        let _ = out.send(Event::Run(msg.id - 1));
                        ctx.request_repaint();
                    }
                }
                for n in registered {
                    UnregisterHotKey(0, n);
                }
            });
            let _ = tx.send(keys);
            Self {
                window,
                tx,
                rx,
                active: keys,
            }
        }
        pub fn sync(&mut self, keys: [Hotkey; 6]) {
            if self.active != keys {
                self.active = keys;
                let _ = self.tx.send(keys);
            }
        }
    }
}

fn storage_size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / 1073741824.)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / 1048576.)
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}
fn disk_free(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            p: *const u16,
            free: *mut u64,
            size: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }
    let dir = path.ancestors().find(|p| p.exists()).unwrap_or(app_dir());
    let name: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut value = 0;
    unsafe {
        GetDiskFreeSpaceExW(
            name.as_ptr(),
            &mut value,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
    value
}
fn format_time(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}
const AREA_SIZES: [(i32, i32); 4] = [(640, 360), (1280, 720), (1920, 1080), (2560, 1440)];
const ENCODERS: [&str; 5] = [
    "自动选择",
    "CPU · x264",
    "AMD AMF",
    "NVIDIA NVENC",
    "Intel QSV",
];
const CORNERS: [&str; 4] = ["左上", "右上", "左下", "右下"];
const MODES: [&str; 5] = ["区域", "全屏幕", "窗口", "摄像头", "仅音频"];

fn safe_stem(value: &str) -> String {
    let clean: String = value
        .chars()
        .take(80)
        .map(|c| {
            if c.is_control() || r#"\/:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = clean.trim_matches([' ', '.']);
    if s.is_empty() {
        "Capture".into()
    } else {
        s.to_owned()
    }
}
mod settings {
    use super::*;
    #[derive(Serialize, Deserialize, Clone)]
    #[serde(default)]
    pub(super) struct Settings {
        pub(super) out: String,
        pub(super) mode: usize,
        pub(super) fps: u32,
        pub(super) quality: u32,
        pub(super) format: String,
        pub(super) image: String,
        pub(super) cursor: bool,
        pub(super) sound: bool,
        pub(super) mic: bool,
        pub(super) rect: [i32; 4],
        pub(super) following: bool,
        pub(super) follow_size: [i32; 2],
        pub(super) history: Vec<[i32; 4]>,
        pub(super) window_audio: bool,
        pub(super) bar_mode: usize,
        pub(super) size: String,
        pub(super) camera: String,
        pub(super) window: String,
        // A handle is valid for one process lifetime. Keep only the title and the client-relative crop on disk.
        #[serde(skip)]
        pub(super) window_id: Option<desktop::WindowId>,
        #[serde(default)]
        pub(super) window_crop: Option<[i32; 4]>,
        pub(super) stop_after: u32,
        pub(super) top: bool,
        pub(super) dark_ui: bool,
        pub(super) group: usize,
        pub(super) naming: usize,
        pub(super) prefix: String,
        pub(super) shutter: bool,
        pub(super) photo_logo: bool,
        pub(super) logo: bool,
        pub(super) logo_path: String,
        pub(super) logo_pos: usize,
        pub(super) logo_width: u32,
        pub(super) logo_margin: [u32; 2],
        pub(super) opacity: u32,
        pub(super) font_size: u32,
        pub(super) custom: [u32; 2],
        pub(super) cursor_glow: bool,
        pub(super) glow_alpha: u32,
        pub(super) glow_size: i32,
        pub(super) colors: [[u8; 3]; 3],
        pub(super) fast_capture: bool,
        pub(super) priority: bool,
        pub(super) idle_pause: u32,
        pub(super) max_mb: u32,
        pub(super) silence_stop: u32,
        pub(super) wav: bool,
        pub(super) denoise: bool,
        pub(super) ptt: u8,
        pub(super) beep: bool,
        pub(super) clean_bg: bool,
        pub(super) own_camera: bool,
        pub(super) tips: bool,
        pub(super) show_shortcuts: bool,
        pub(super) capture_hide: bool,
        pub(super) cache: bool,
        pub(super) start_tray: bool,
        pub(super) start_full: bool,
        pub(super) key_pos: usize,
        pub(super) key_font: u32,
        pub(super) click_sound: [bool; 2],
        pub(super) jpeg_preset: usize,
        pub(super) keys: [Hotkey; 6],
        pub(super) monitor: String,
        pub(super) encoder: usize,
        pub(super) audio_rate: u32,
        pub(super) bitrate: u32,
        pub(super) channels: u8,
        pub(super) volumes: [u32; 2],
        pub(super) endpoints: [String; 2],
        pub(super) save_audio: bool,
        pub(super) photo_cursor: bool,
        pub(super) jpeg_quality: u32,
        pub(super) interval_ms: u64,
        pub(super) repeat: bool,
        pub(super) delay: u32,
        pub(super) minimize: bool,
        pub(super) clicks: bool,
        pub(super) click_radius: i32,
        pub(super) live_preview: bool,
        pub(super) pip: bool,
        pub(super) pip_width: i32,
        pub(super) pip_pos: usize,
        pub(super) caption: String,
        pub(super) caption_on: bool,
        pub(super) caption_pos: usize,
    }
    impl Default for Settings {
        fn default() -> Self {
            Self {
                out: shell::default_output(),
                mode: 1,
                fps: 30,
                quality: 80,
                format: "MP4".into(),
                image: "PNG".into(),
                cursor: true,
                sound: true,
                mic: false,
                rect: [0, 0, 640, 360],
                following: false,
                follow_size: [1280, 720],
                history: vec![],
                window_audio: false,
                bar_mode: 0,
                size: "1080p".into(),
                camera: String::new(),
                window: String::new(),
                window_id: None,
                window_crop: None,
                stop_after: 0,
                top: false,
                dark_ui: false,
                group: 0,
                naming: 0,
                prefix: "ScreenStudio".into(),
                shutter: false,
                photo_logo: false,
                logo: false,
                logo_path: String::new(),
                logo_pos: 8,
                logo_width: 160,
                logo_margin: [2, 2],
                opacity: 90,
                font_size: 26,
                custom: [1920, 1080],
                cursor_glow: false,
                glow_alpha: 25,
                glow_size: 32,
                colors: [[255, 52, 70], [0, 127, 255], [255, 230, 0]],
                fast_capture: true,
                priority: false,
                idle_pause: 0,
                max_mb: 0,
                silence_stop: 0,
                wav: true,
                denoise: false,
                ptt: 0,
                beep: false,
                clean_bg: false,
                own_camera: false,
                tips: true,
                show_shortcuts: false,
                capture_hide: false,
                cache: false,
                start_tray: false,
                start_full: false,
                key_pos: 6,
                key_font: 40,
                click_sound: [false; 2],
                jpeg_preset: 1,
                keys: key_defaults(),
                monitor: String::new(),
                encoder: 0,
                audio_rate: 44100,
                bitrate: 160,
                channels: 2,
                volumes: [100, 100],
                endpoints: Default::default(),
                save_audio: false,
                photo_cursor: true,
                jpeg_quality: 92,
                interval_ms: 1000,
                repeat: false,
                delay: 0,
                minimize: false,
                clicks: false,
                click_radius: 24,
                live_preview: true,
                pip: false,
                pip_width: 320,
                pip_pos: 3,
                caption: String::new(),
                caption_on: false,
                caption_pos: 0,
            }
        }
    }
    impl Settings {
        pub fn load() -> Self {
            let mut s: Self = fs::read(app_dir().join("settings.json"))
                .ok()
                .and_then(|x| serde_json::from_slice(&x).ok())
                .unwrap_or_default();
            // Older portable builds saved the default as a relative or absolute path.
            if s.out.trim().is_empty() || s.out_dir() == app_dir().join("recordings") {
                s.out = shell::default_output();
            }
            if s.mode > 4 {
                s.mode = 1;
            }
            s.fps = s.fps.clamp(1, 120);
            s.quality = s.quality.clamp(1, 100);
            s.bar_mode = s.bar_mode.min(2);
            if s.history.is_empty() && s.rect[2] > 1 && s.rect[3] > 1 {
                s.history.push(s.rect);
            }
            s.interval_ms = s.interval_ms.clamp(100, 9_999_000);
            s.pip_pos = s.pip_pos.min(3);
            s.logo_pos = s.logo_pos.min(8);
            s.caption_pos = s.caption_pos.min(3);
            s.encoder = s.encoder.min(4);
            for k in &mut s.keys {
                k.number = k.number.clamp(1, KEYS.len() as u8);
                if k.number > 12 && !k.ctrl && !k.alt {
                    k.ctrl = true;
                }
            }
            s
        }
        pub fn save(&self) -> std::io::Result<()> {
            fs::write(
                app_dir().join("settings.json"),
                serde_json::to_vec_pretty(self)?,
            )
        }
        pub fn out_dir(&self) -> PathBuf {
            app_dir().join(&self.out)
        }
        pub fn follows(&self) -> bool {
            self.mode == 0 && self.following
        }
        pub fn remember(&mut self, r: [i32; 4]) {
            self.history.retain(|old| *old != r);
            self.history.insert(0, r);
            self.history.truncate(5);
        }
        pub fn choose_window(&mut self, t: &desktop::Target, crop: Option<[i32; 4]>) {
            self.mode = 2;
            self.window = t.title.clone();
            self.window_id = Some(t.id);
            self.window_crop = crop;
        }
        pub fn resolve_window(&mut self) -> Result<(), String> {
            if self.mode != 2 {
                return Ok(());
            }
            let t = if let Some(id) = self.window_id {
                desktop::window(id.hwnd)
                    .filter(|t| t.id == id)
                    .ok_or("原窗口已关闭或最小化，请重新选择")?
            } else {
                if self.window.trim().is_empty() {
                    return Err("请点击要录制的窗口".into());
                }
                desktop::matching(&desktop::windows(), &self.window)?
            };
            if desktop::bounds(t.client, self.window_crop).is_none() {
                return Err("窗口尺寸已改变，请重新框选".into());
            }
            self.choose_window(&t, self.window_crop);
            Ok(())
        }
        pub fn validate(&self, screenshot: bool) -> Result<(), String> {
            if self.out.trim().is_empty() {
                return Err("请选择输出文件夹".into());
            }
            if self.follows() {
                let [w, h] = self.follow_size;
                let [_, _, sw, sh] = desktop::screen("*")?;
                if w < 2 || h < 2 || w > sw || h > sh {
                    return Err("追随鼠标的画面尺寸超过当前桌面".into());
                }
            }
            if self.mode == 1 {
                desktop::screen(&self.monitor)?;
            }
            if (if screenshot {
                self.photo_logo
            } else {
                self.logo && self.mode != 4
            }) && !Path::new(&self.logo_path).is_file()
            {
                return Err("请选择水印图片".into());
            }
            if !screenshot && self.overlay() && self.camera.trim().is_empty() {
                return Err("请为画中画选择摄像头".into());
            }
            match self.mode {
                0 if self.rect[2] < 2 || self.rect[3] < 2 => Err("请框选有效的录制区域".into()),
                2 if self.window.trim().is_empty() => Err("请点击要录制的窗口".into()),
                2 if self.window_id.is_some()
                    && self
                        .window_id
                        .and_then(desktop::client_rect)
                        .and_then(|r| desktop::bounds(r, self.window_crop))
                        .is_none() =>
                {
                    Err("窗口不可用或已缩小，请重新选择".into())
                }
                3 if self.camera.trim().is_empty() => Err("请先在录制目标中选择摄像头".into()),
                4 if screenshot => Err("请先选择要截图的画面".into()),
                4 if !self.sound && !self.mic => Err("仅音频模式需要开启系统声音或麦克风".into()),
                0..=4 => Ok(()),
                _ => Err("请选择录制目标".into()),
            }
        }
        pub fn stem(&self) -> String {
            let raw = match self.mode {
                2 => self.window.as_str(),
                3 => self.camera.as_str(),
                m => MODES[m],
            };
            safe_stem(raw)
        }
        pub fn audio_process(&self) -> Result<Option<u32>, String> {
            if self.mode != 2 || !self.window_audio {
                return Ok(None);
            }
            let id = self.window_id.ok_or("请重新选择声音来源窗口")?;
            if desktop::client_rect(id).is_none() {
                return Err("所选窗口不可用".into());
            }
            Ok(Some(id.pid))
        }
        pub fn mic_gated(&self) -> bool {
            self.ptt > 0 && ((unsafe { GetAsyncKeyState(0x20) < 0 }) == (self.ptt == 2))
        }
        pub fn directory(&self, kind: usize) -> PathBuf {
            let base = self.out_dir();
            match self.group {
                1 => base.join(self.stem()),
                2 => base.join(["Videos", "Images", "Audios"][kind]),
                3 => base.join(chrono::Local::now().format("%Y-%m-%d").to_string()),
                _ => base,
            }
        }
        pub fn filename(&self, kind: usize, id: &str, ext: &str) -> String {
            let name = match self.naming {
                1 => self.stem(),
                2 => safe_stem(&self.prefix),
                3 => return format!("{id}.{ext}"),
                _ => ["Capture", "Image", "Audio"][kind].into(),
            };
            format!("{name} {id}.{ext}")
        }
        /// A user-selected region is a pixel rectangle, independent of the full-screen preset.
        pub fn selection_size(&self) -> Option<[i32; 2]> {
            match self.mode {
                0 if self.follows() => Some(self.follow_size),
                0 => Some([self.rect[2], self.rect[3]]),
                2 => self.window_crop.map(|[_, _, w, h]| [w, h]),
                _ => None,
            }
        }

        pub fn exact_odd_size(&self) -> bool {
            self.selection_size().is_some_and(|[w, h]| w % 2 != 0 || h % 2 != 0)
        }

        pub fn video_size(&self) -> String {
            if let Some([w, h]) = self.selection_size() {
                return format!("{w} × {h}");
            }
            match self.size.as_str() {
                "适合宽度" => format!("宽 {} px", self.custom[0]),
                "适合高度" => format!("高 {} px", self.custom[1]),
                "自定义" => format!("{} × {}", self.custom[0], self.custom[1]),
                _ => self.size.clone(),
            }
        }
        pub fn overlay(&self) -> bool {
            self.mode <= 2 && self.pip
        }
        pub fn audio_desc(&self) -> String {
            if !self.mic && !self.sound {
                return "关闭".into();
            }
            format!(
                "AAC · {} kHz · {} · {} kbps",
                self.audio_rate as f32 / 1000.,
                if self.channels == 1 {
                    "单声道"
                } else {
                    "立体声"
                },
                self.bitrate
            )
        }
        pub fn target(&self) -> String {
            match self.mode {
                0 if self.follows() => format!(
                    "追随鼠标   ·   {} × {}",
                    self.follow_size[0], self.follow_size[1]
                ),
                0 => format!(
                    "{} × {}   ·   ({}, {})",
                    self.rect[2], self.rect[3], self.rect[0], self.rect[1]
                ),
                1 => match desktop::screen(&self.monitor) {
                    Ok([_, _, w, h]) => format!(
                        "{}   ·   {w} × {h}",
                        match self.monitor.as_str() {
                            "" => "主显示器",
                            "*" => "全部显示器",
                            id => id.trim_start_matches(r"\\.\"),
                        }
                    ),
                    Err(e) => e,
                },
                2 => {
                    if let Some(id) = self.window_id {
                        match desktop::client_rect(id)
                            .and_then(|r| desktop::bounds(r, self.window_crop))
                        {
                            Some([_, _, w, h]) => format!(
                                "{w} × {h}  ·  {}{}",
                                if self.window_crop.is_some() {
                                    "局部  ·  "
                                } else {
                                    ""
                                },
                                self.window
                            ),
                            None => "窗口已关闭或最小化，请重新选择".into(),
                        }
                    } else if self.window.is_empty() {
                        "点选要录制的窗口".into()
                    } else {
                        self.window.clone()
                    }
                }
                3 => {
                    if self.camera.is_empty() {
                        "选择摄像头".into()
                    } else {
                        self.camera.clone()
                    }
                }
                _ => match (self.sound, self.mic) {
                    (true, true) => "系统声音 + 麦克风",
                    (true, false) => "系统声音",
                    (false, true) => "麦克风",
                    _ => "请开启一个声源",
                }
                .into(),
            }
        }
        pub fn tracks(&self) -> impl Iterator<Item = (&'static str, bool)> {
            [(self.sound, "system", false), (self.mic, "mic", true)]
                .into_iter()
                .filter_map(|(active, label, mic)| active.then_some((label, mic)))
        }
        pub fn extension(&self) -> &'static str {
            if self.mode == 4 {
                "m4a"
            } else if self.format == "AVI" {
                "avi"
            } else {
                "mp4"
            }
        }
    }
}
use settings::Settings;

mod effects {
    use super::*;
    pub fn at_corner(which: usize, margin: i32, text: bool) -> String {
        let (x, y) = if text {
            ("w-tw", "h-th")
        } else {
            ("W-w", "H-h")
        };
        let left = if which % 2 == 0 {
            margin.to_string()
        } else {
            format!("{x}-{margin}")
        };
        let top = if which < 2 {
            margin.to_string()
        } else {
            format!("{y}-{margin}")
        };
        format!("x={left}:y={top}")
    }

    pub fn logo_filter(s: &Settings, index: usize, input: &str) -> String {
        let [mx, my] = s.logo_margin;
        let axis = |n: usize, m: u32, full: &str, obj: &str| match n {
            0 => format!("{full}*{m}/100"),
            1 => format!("({full}-{obj})/2"),
            _ => format!("{full}-{obj}-{full}*{m}/100"),
        };
        let x = axis(s.logo_pos % 3, mx, "W", "w");
        let y = axis(s.logo_pos / 3, my, "H", "h");
        let alpha = s.opacity as f32 / 100.;
        format!("[{index}:v]scale={}:-2,format=rgba,colorchannelmixer=aa={alpha}[logo];[{input}][logo]overlay=x={x}:y={y}:repeatlast=1[marked]",s.logo_width)
    }

    pub fn configure(
        c: &mut Command,
        s: &Settings,
        dir: &Path,
        scale: &str,
        pattern: bool,
    ) -> Result<(), String> {
        let mut vf = scale.to_owned();
        if s.caption_on && !s.caption.trim().is_empty() {
            fs::write(
                dir.join("caption.txt"),
                s.caption
                    .trim()
                    .replace(
                        "{日期}",
                        &chrono::Local::now().format("%Y-%m-%d").to_string(),
                    )
                    .replace(
                        "{时间}",
                        &chrono::Local::now().format("%H:%M:%S").to_string(),
                    ),
            )
            .map_err(|e| e.to_string())?;
            let font = if Path::new("C:/Windows/Fonts/msyh.ttc").is_file() {
                "msyh.ttc"
            } else {
                "arial.ttf"
            };
            vf.push_str(&format!(r",drawtext=fontfile='C\:/Windows/Fonts/{font}':textfile=caption.txt:expansion=none:fontsize={}:fontcolor=white:box=1:boxcolor=black@0.52:boxborderw=8:{}", s.font_size,at_corner(s.caption_pos,20,true)));
        }
        if s.overlay() {
            if pattern {
                c.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=0x00c59a:s=320x180:r=30,realtime",
                ]);
            } else {
                c.args([
                    "-thread_queue_size",
                    "64",
                    "-rtbufsize",
                    "128M",
                    "-use_wallclock_as_timestamps",
                    "1",
                    "-f",
                    "dshow",
                    "-i",
                    &format!("video={}", s.camera),
                ]);
            }
        }
        let mut filter = format!("[0:v]setpts=PTS-STARTPTS,{vf}[bg]");
        let mut out = "bg";
        if s.overlay() && !s.own_camera {
            let key = if s.clean_bg {
                ",format=yuva420p,chromakey=0x00FF00:0.19:0.08"
            } else {
                ""
            };
            filter.push_str(&format!(";[1:v]setpts=PTS-STARTPTS,scale={}:-2{key}[cam];[bg][cam]overlay={}:eof_action=pass[screen]",s.pip_width,at_corner(s.pip_pos,16,false)));
            out = "screen";
        }
        if s.logo {
            c.arg("-i").arg(&s.logo_path);
            filter.push(';');
            filter.push_str(&logo_filter(s, if s.overlay() { 2 } else { 1 }, out));
            out = "marked";
        }
        if s.live_preview {
            // Split *after* the recording filters; the small branch never sets
            // the recorded file's frame rate, dimensions or pixel format.
            filter.push_str(&format!(
                ";[{out}]split=2[record][tap];[tap]{}",
                liveview::filter()
            ));
            if s.overlay() && s.own_camera {
                // Show the separate camera file as an inset only in the UI.
                filter.push_str(&format!("[mini];[1:v]setpts=PTS-STARTPTS,fps=8,scale=112:-2[mini_cam];[mini][mini_cam]overlay={}:eof_action=pass,format=rgb24",at_corner(s.pip_pos,6,false)));
            }
            filter.push_str("[preview]");
            out = "record";
        }
        if out == "bg" {
            c.args(["-map", "0:v:0", "-vf", &vf]);
        } else {
            c.args(["-filter_complex", &filter, "-map", &format!("[{out}]")]);
        }
        Ok(())
    }

    fn circle(r: i32, ry: i32) -> String {
        let k = (r as f32 * 0.5523).round() as i32;
        let ky = (ry as f32 * 0.5523).round() as i32;
        format!("m 0 {ry} b 0 {} {} 0 {r} 0 b {} 0 {} {} {} {ry} b {} {} {} {} {r} {} b {} {} 0 {} 0 {ry}",ry-ky,r-k,r+k,2*r,ry-ky,2*r,2*r,ry+ky,r+k,2*ry,2*ry,r-k,2*ry,ry+ky)
    }
    fn time(t: u64) -> String {
        format!(
            "{}:{:02}:{:02}.{:02}",
            t / 360000,
            t / 6000 % 60,
            t / 100 % 60,
            t % 100
        )
    }
    #[derive(Default)]
    pub struct Clicks {
        down: [bool; 2],
        events: String,
        point: Option<(i32, i32)>,
        since: u64,
        last_tick: u64,
        last_key: Option<&'static str>,
    }
    impl Clicks {
        pub fn add(
            &mut self,
            dt: Duration,
            rect: [i32; 4],
            cursor: [i32; 2],
            rgb: [u8; 3],
            radius: i32,
        ) {
            let [x, y, w, h] = rect;
            let (u, v) = (cursor[0] - x, cursor[1] - y);
            if u < 0 || v < 0 || u >= w || v >= h {
                return;
            }
            // Map the target to a common coordinate system. ASS rescales it at export.
            let (px, py) = (u * 1920 / w, v * 1080 / h);
            let r = radius;

            let ry = (r as f32 * w as f32 / h as f32 * 1080. / 1920.).round() as i32;
            let [red, green, blue] = rgb;
            let color = format!("{blue:02X}{green:02X}{red:02X}");
            let start = (dt.as_millis() / 10) as u64;
            let path = circle(r, ry);
            self.events.push_str(&format!("Dialogue: 0,{},{},Ring,,0,0,0,,{{\\an5\\pos({px},{py})\\fad(0,320)\\bord3\\shad0\\1c&H{color}&\\3c&H{color}&\\1a&HAB&\\p1}}{path}\n", time(start),time(start+42)));
        }

        fn hover(&mut self, t: u64, s: &Settings) {
            if t < self.last_tick + 3 {
                return;
            }
            self.last_tick = t;
            let point = desktop::click_area(s).zip(desktop::mouse_pos()).and_then(
                |([x, y, w, h], [mx, my])| {
                    let (u, v) = (mx - x, my - y);
                    if u < 0 || v < 0 || u >= w || v >= h {
                        return None;
                    }
                    Some((u * 1920 / w, v * 1080 / h))
                },
            );
            if point == self.point {
                return;
            }
            self.end_glow(t, s);
            self.point = point;
            self.since = t;
        }
        pub fn end_glow(&mut self, t: u64, s: &Settings) {
            if let Some((x, y)) = self.point.take() {
                let [r, g, b] = s.colors[2];
                let a = 255 - s.glow_alpha.min(100) * 255 / 100;
                let radius = s.glow_size;
                self.events.push_str(&format!("Dialogue: 0,{},{},Ring,,0,0,0,,{{\\an5\\pos({x},{y})\\bord0\\shad0\\1c&H{b:02X}{g:02X}{r:02X}&\\1a&H{a:02X}&\\p1}}{}\n",time(self.since),time(t.max(self.since+1)),circle(radius,radius)));
            }
        }
        pub fn sample(&mut self, s: &Settings, dt: Duration) {
            let t = (dt.as_millis() / 10) as u64;
            if s.cursor_glow {
                self.hover(t, s);
            }
            if s.show_shortcuts {
                // Presentation shortcuts only. Ordinary typed text is never collected.
                let ctrl = unsafe { GetAsyncKeyState(0x11) < 0 };
                let candidates: &[(i32, &str)] = if ctrl {
                    &[
                        (0x43, "Ctrl + C"),
                        (0x56, "Ctrl + V"),
                        (0x5a, "Ctrl + Z"),
                        (0x53, "Ctrl + S"),
                        (0x41, "Ctrl + A"),
                    ]
                } else {
                    &[
                        (0x21, "Page Up"),
                        (0x22, "Page Down"),
                        (0x1b, "Esc"),
                        (0x25, "Left"),
                        (0x27, "Right"),
                        (0x74, "F5"),
                    ]
                };
                let current = candidates
                    .iter()
                    .find(|(key, _)| unsafe { GetAsyncKeyState(*key) < 0 })
                    .map(|(_, label)| *label);
                if let Some(name) = current {
                    if self.last_key != Some(name) {
                        let pos = [7, 8, 9, 4, 5, 6, 1, 2, 3][s.key_pos.min(8)];
                        self.events.push_str(&format!("Dialogue: 2,{},{},Ring,,40,40,42,,{{\\an{pos}\\fs{}\\bord3\\3c&H202020&\\fad(30,220)}}{name}\n",time(t),time(t+115),s.key_font));
                    }
                }
                self.last_key = current;
            }
            let keys = unsafe { [GetAsyncKeyState(1) < 0, GetAsyncKeyState(2) < 0] };
            for (i, &pressed) in keys.iter().enumerate() {
                if pressed && !self.down[i] {
                    if let (Some(rect), Some(point)) =
                        (desktop::click_area(s), desktop::mouse_pos())
                    {
                        if s.clicks {
                            self.add(dt, rect, point, s.colors[i], s.click_radius);
                        }
                        if s.click_sound[i]
                            && point[0] >= rect[0]
                            && point[0] < rect[0] + rect[2]
                            && point[1] >= rect[1]
                            && point[1] < rect[1] + rect[3]
                        {
                            controls::shutter();
                        }
                    }
                }
            }
            self.down = keys;
        }
        pub fn write(&self, dir: &Path) -> std::io::Result<()> {
            if self.events.is_empty() {
                return Ok(());
            }
            let head="[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nScaledBorderAndShadow: yes\n[V4+ Styles]\nFormat: Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,Bold,Italic,Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,Encoding\nStyle: Ring,Microsoft YaHei,20,&H00FFFFFF,&H00FFFFFF,&H00FFFFFF,&H00000000,0,0,0,0,100,100,0,0,1,2,0,5,0,0,0,1\n[Events]\nFormat: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text\n";
            fs::write(dir.join("clicks.ass"), format!("{head}{}", self.events))
        }
    }
}

mod follow {
    use super::*;
    use windows::Win32::{
        Graphics::Gdi::*,
        UI::WindowsAndMessaging::{
            DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HICON,
            ICONINFO,
        },
    };
    pub fn centered([x, y]: [i32; 2], [w, h]: [i32; 2], [left, top, sw, sh]: [i32; 4]) -> [i32; 4] {
        let w = w.clamp(2, sw.max(2));
        let h = h.clamp(2, sh.max(2));
        [
            (x - w / 2).clamp(left, left + sw - w),
            (y - h / 2).clamp(top, top + sh - h),
            w,
            h,
        ]
    }
    pub fn area(size: [i32; 2]) -> Option<[i32; 4]> {
        Some(centered(
            desktop::mouse_pos()?,
            size,
            desktop::screen("*").ok()?,
        ))
    }

    // A single top-down DIB is reused for every moving crop. No desktop-wide frame buffer.
    pub struct Surface {
        source: HDC,
        dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        data: *mut u8,
        w: i32,
        h: i32,
    }
    impl Surface {
        pub fn new(w: i32, h: i32) -> Result<Self, String> {
            unsafe {
                let source = GetDC(None);
                let dc = CreateCompatibleDC(source);
                let mut pixels = std::ptr::null_mut();
                let mut info = BITMAPINFO::default();
                info.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                };
                let bitmap =
                    match CreateDIBSection(source, &info, DIB_RGB_COLORS, &mut pixels, None, 0) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = DeleteDC(dc);
                            ReleaseDC(None, source);
                            return Err(e.to_string());
                        }
                    };
                let old = SelectObject(dc, bitmap);
                Ok(Self {
                    source,
                    dc,
                    bitmap,
                    old,
                    data: pixels.cast(),
                    w,
                    h,
                })
            }
        }
        pub fn size(&self) -> [i32; 2] {
            [self.w, self.h]
        }
        // Only scale the requested client or desktop rectangle into this small DIB.
        pub fn thumbnail(
            &mut self,
            window: Option<desktop::WindowId>,
            [x, y, w, h]: [i32; 4],
        ) -> Option<egui::ColorImage> {
            use windows::Win32::Foundation::HWND;
            unsafe {
                let hwnd = HWND(window.map_or(0, |id| id.hwnd) as *mut _);
                let src = if window.is_some() {
                    GetDC(hwnd)
                } else {
                    self.source
                };
                if src.is_invalid() {
                    return None;
                }
                SetStretchBltMode(self.dc, HALFTONE);
                let _ = SetBrushOrgEx(self.dc, 0, 0, None);
                let copied =
                    StretchBlt(self.dc, 0, 0, self.w, self.h, src, x, y, w, h, SRCCOPY).as_bool();
                if window.is_some() {
                    ReleaseDC(hwnd, src);
                }
                if !copied {
                    return None;
                }
                let _ = GdiFlush();
                let size = [self.w as usize, self.h as usize];
                let pixels = std::slice::from_raw_parts(self.data, size[0] * size[1] * 4)
                    .chunks_exact(4)
                    .map(|b| Color32::from_rgb(b[2], b[1], b[0]))
                    .collect();
                Some(egui::ColorImage { size, pixels })
            }
        }

        pub fn capture(&self, x: i32, y: i32, cursor: bool) -> Result<&[u8], String> {
            unsafe {
                BitBlt(
                    self.dc,
                    0,
                    0,
                    self.w,
                    self.h,
                    self.source,
                    x,
                    y,
                    SRCCOPY | CAPTUREBLT,
                )
                .map_err(|e| e.to_string())?;
                if cursor {
                    let mut pos = CURSORINFO {
                        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetCursorInfo(&mut pos).is_ok() && pos.flags == CURSOR_SHOWING {
                        let icon = HICON(pos.hCursor.0);
                        let mut info = ICONINFO::default();
                        if GetIconInfo(icon, &mut info).is_ok() {
                            let _ = DrawIconEx(
                                self.dc,
                                pos.ptScreenPos.x - x - info.xHotspot as i32,
                                pos.ptScreenPos.y - y - info.yHotspot as i32,
                                icon,
                                0,
                                0,
                                0,
                                None,
                                DI_NORMAL,
                            );
                            if !info.hbmColor.0.is_null() {
                                let _ = DeleteObject(info.hbmColor);
                            }
                            let _ = DeleteObject(info.hbmMask);
                        }
                    }
                }
                let _ = GdiFlush();
                Ok(std::slice::from_raw_parts(
                    self.data,
                    (self.w * self.h * 4) as usize,
                ))
            }
        }
    }
    impl Drop for Surface {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap);
                let _ = DeleteDC(self.dc);
                ReleaseDC(None, self.source);
            }
        }
    }
    pub struct Feed {
        stop: Arc<std::sync::atomic::AtomicBool>,
        worker: thread::JoinHandle<Result<(), String>>,
    }
    impl Feed {
        pub fn start(s: &Settings, mut input: std::process::ChildStdin) -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = stop.clone();
            let [w, h] = s.follow_size;
            let fps = s.fps;
            let cursor = s.cursor;
            let worker = thread::spawn(move || {
                let surface = Surface::new(w, h)?;
                let world = desktop::screen("*")?;
                let period = Duration::from_secs_f64(1. / fps as f64);
                let mut due = Instant::now();
                while !flag.load(Ordering::Acquire) {
                    let pos = desktop::mouse_pos().ok_or("鼠标位置不可用")?;
                    let [x, y, _, _] = centered(pos, [w, h], world);
                    let bytes = surface.capture(x, y, cursor)?;
                    if input.write_all(bytes).is_err() {
                        break;
                    }
                    due += period;
                    let now = Instant::now();
                    if due > now {
                        thread::park_timeout(due - now);
                    } else {
                        due = now;
                    }
                }
                Ok(())
            });
            Self { stop, worker }
        }
        pub fn stop(&self) {
            self.stop.store(true, Ordering::Release);
            self.worker.thread().unpark();
        }
        pub fn finish(self) -> Result<(), String> {
            self.worker
                .join()
                .map_err(|_| "追随鼠标采集异常".to_string())?
        }
    }
}

// Preview pixels stay in memory. Screen and camera producers overwrite a single
// slot so a slow or hidden UI cannot queue frames or hold up the encoder.
mod liveview {
    use super::*;
    use std::{io::Read, sync::Mutex};

    const WIDTH: usize = 448;
    const HEIGHT: usize = 252;
    const PERIOD: Duration = Duration::from_millis(125);
    type Frame = Result<egui::ColorImage, &'static str>;

    #[derive(Default, Clone)]
    pub struct Frames(Arc<Mutex<Option<Frame>>>);

    impl Frames {
        pub(super) fn put(&self, frame: Frame) {
            *self.0.lock().unwrap() = Some(frame);
        }
        pub fn take(&self) -> Option<Frame> {
            self.0.lock().unwrap().take()
        }
        pub fn reader(
            &self,
            mut pipe: impl Read + Send + 'static,
            standalone: bool,
        ) -> thread::JoinHandle<()> {
            let out = self.clone();
            thread::spawn(move || {
                let mut buf = vec![0; WIDTH * HEIGHT * 3];
                while pipe.read_exact(&mut buf).is_ok() {
                    out.put(Ok(egui::ColorImage::from_rgb([WIDTH, HEIGHT], &buf)));
                }
                if standalone {
                    out.put(Err("摄像头不可用"));
                }
            })
        }
    }

    pub fn filter() -> String {
        format!("fps=8,scale={WIDTH}:{HEIGHT}:flags=fast_bilinear:force_original_aspect_ratio=decrease,pad={WIDTH}:{HEIGHT}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=rgb24")
    }
    pub fn output(c: &mut Command) {
        c.args([
            "-an",
            "-c:v",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-flush_packets",
            "1",
            "pipe:1",
        ]);
    }

    #[derive(Clone, PartialEq, Eq)]
    enum Target {
        Screen(String),
        Region([i32; 4]),
        Follow([i32; 2]),
        Window(desktop::WindowId, Option<[i32; 4]>),
    }
    impl Target {
        fn selected(s: &Settings) -> Option<Self> {
            match s.mode {
                0 if s.follows() => Some(Self::Follow(s.follow_size)),
                0 => Some(Self::Region(s.rect)),
                1 => Some(Self::Screen(s.monitor.clone())),
                2 => Some(Self::Window(s.window_id?, s.window_crop)),
                _ => None,
            }
        }
        fn frame(&self, buffer: &mut Option<follow::Surface>) -> Frame {
            let (window, rect) = match self {
                Self::Window(id, crop) => {
                    let [_, _, w, h] = desktop::client_rect(*id).ok_or("窗口不可用")?;
                    let rect = desktop::bounds([0, 0, w, h], *crop).ok_or("请重新框选")?;
                    (Some(*id), rect)
                }
                Self::Follow(size) => (None, follow::area(*size).ok_or("鼠标位置不可用")?),
                Self::Region(r) => (None, *r),
                Self::Screen(name) => (None, desktop::screen(name).map_err(|_| "显示器已断开")?),
            };
            let [_, _, w, h] = rect;
            if w < 2 || h < 2 {
                return Err("请选择录制区域");
            }
            let factor = (WIDTH as f32 / w as f32)
                .min(HEIGHT as f32 / h as f32)
                .min(1.);
            let dims = [
                (w as f32 * factor).round().max(1.) as i32,
                (h as f32 * factor).round().max(1.) as i32,
            ];
            if buffer.as_ref().map(|b| b.size()) != Some(dims) {
                *buffer = Some(follow::Surface::new(dims[0], dims[1]).map_err(|_| "无法预览画面")?);
            }
            buffer
                .as_mut()
                .unwrap()
                .thumbnail(window, rect)
                .ok_or("无法预览画面")
        }
    }

    struct Screen {
        target: Target,
        feed: Frames,
        _stop: mpsc::Sender<()>,
    }

    impl Screen {
        fn start(target: Target) -> Self {
            let (stop, rx) = mpsc::channel();
            let feed = Frames::default();
            let frames = feed.clone();
            let source = target.clone();
            thread::spawn(move || {
                let mut surface = None;
                loop {
                    frames.put(source.frame(&mut surface));
                    if !matches!(
                        rx.recv_timeout(PERIOD),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            });
            Self {
                target,
                feed,
                _stop: stop,
            }
        }
    }

    struct Camera {
        device: String,
        feed: Frames,
        child: Option<Child>,
    }

    impl Camera {
        fn start(device: &str) -> Self {
            let mut command = cmd();
            command
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-nostdin",
                    "-rtbufsize",
                    "32M",
                    "-f",
                    "dshow",
                    "-i",
                ])
                .arg(format!("video={device}"))
                .args(["-vf", &filter()]);
            output(&mut command);
            let feed = Frames::default();
            let child = match command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    feed.reader(child.stdout.take().unwrap(), true);
                    Some(child)
                }
                Err(_) => {
                    feed.put(Err("摄像头启动失败"));
                    None
                }
            };
            Self {
                device: device.to_owned(),
                feed,
                child,
            }
        }
    }
    impl Drop for Camera {
        fn drop(&mut self) {
            // This is the preview-only DirectShow process. Wait for the handle to
            // close before handing the device to the recorder or snapshot tool.
            if let Some(child) = &mut self.child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[derive(Default)]
    pub struct Picture {
        pub texture: Option<egui::TextureHandle>,
        pub error: Option<&'static str>,
    }

    impl Picture {
        fn refresh(&mut self, ctx: &egui::Context, feed: &Frames, name: &str) {
            match feed.take() {
                Some(Ok(image)) => {
                    self.error = None;
                    let opts = egui::TextureOptions::LINEAR;
                    if let Some(t) = &mut self.texture {
                        t.set(image, opts);
                    } else {
                        self.texture = Some(ctx.load_texture(name, image, opts));
                    }
                }
                Some(Err(msg)) => {
                    self.texture = None;
                    self.error = Some(msg);
                }
                None => {}
            }
        }
    }

    #[derive(Default)]
    pub struct View {
        screen: Option<Screen>,
        camera: Option<Camera>,
        pub primary: Picture,
        pub webcam: Picture,
        recording: bool,
    }

    impl View {
        pub fn stop(&mut self) {
            *self = Self::default();
        }
        pub fn update(
            &mut self,
            ctx: &egui::Context,
            s: &Settings,
            rec: Option<&Recorder>,
            camera_available: bool,
        ) {
            if let Some(r) = rec {
                if !self.recording {
                    self.stop();
                    self.recording = true;
                }
                self.primary.refresh(ctx, &r.frames, "recording-preview");
                return;
            }
            if self.recording {
                self.stop();
            }
            let target = Target::selected(s);
            if self.screen.as_ref().map(|v| &v.target) != target.as_ref() {
                self.screen = target.map(Screen::start);
                self.primary = Picture::default();
            }
            if let Some(screen) = &self.screen {
                self.primary.refresh(ctx, &screen.feed, "desktop-preview");
            }
            let device =
                (camera_available && (s.mode == 3 || s.overlay()) && !s.camera.trim().is_empty())
                    .then_some(s.camera.as_str());
            if self.camera.as_ref().map(|c| c.device.as_str()) != device {
                self.camera = None;
                self.webcam = Picture::default();
                self.camera = device.map(Camera::start);
            }
            if let Some(camera) = &self.camera {
                self.webcam.refresh(ctx, &camera.feed, "camera-preview");
            }
        }
    }

    fn fit(area: egui::Rect, size: Vec2) -> egui::Rect {
        let scale = (area.width() / size.x).min(area.height() / size.y);
        egui::Rect::from_center_size(area.center(), size * scale)
    }
    fn corner(area: egui::Rect, size: Vec2, pos: usize, margin: f32) -> egui::Rect {
        let a = area.shrink(margin);
        let size = size.min(a.size());
        let x = if pos % 2 == 0 {
            a.left()
        } else {
            a.right() - size.x
        };
        let y = if pos < 2 {
            a.top()
        } else {
            a.bottom() - size.y
        };
        egui::Rect::from_min_size(egui::pos2(x, y), size)
    }
    fn video_width(s: &Settings) -> f32 {
        if let Some([w, _]) = s.selection_size() {
            return w.max(2) as f32;
        }
        let [_, _, w, h] = match s.mode {
            1 => desktop::screen(&s.monitor).unwrap_or_default(),
            2 => s
                .window_id
                .and_then(desktop::client_rect)
                .and_then(|r| desktop::bounds(r, s.window_crop))
                .unwrap_or_default(),
            _ => [0; 4],
        };
        let aspect = w as f32 / h.max(1) as f32;
        match s.size.as_str() {
            "适合宽度" | "自定义" => s.custom[0] as f32,
            "适合高度" => s.custom[1] as f32 * aspect,
            "1/2 屏幕" => w as f32 * 0.5,
            s if s.ends_with('p') => {
                s.trim_end_matches('p').parse::<f32>().unwrap_or(1080.) * aspect
            }
            _ => w as f32,
        }
        .max(2.)
    }

    impl View {
        pub fn paint(&self, ui: &egui::Ui, area: egui::Rect, s: &Settings) -> Option<egui::Rect> {
            let p = ui.painter().with_clip_rect(area.intersect(ui.clip_rect()));
            let camera_only = s.mode == 3 && !self.recording;
            let pic = if camera_only {
                &self.webcam
            } else {
                &self.primary
            };
            p.rect_filled(area, 4., rgb(0x101927));
            let mut frame = area;
            if let Some(t) = &pic.texture {
                frame = fit(area, t.size_vec2());
                egui::Image::from_texture(t)
                    .rounding(3.)
                    .paint_at(ui, frame);
            } else {
                let status = if !s.live_preview {
                    "点击开启预览"
                } else if self.recording {
                    pic.error.unwrap_or("正在连接录制画面…")
                } else if s.mode == 2 && s.window_id.is_none() {
                    "点击选择窗口"
                } else if camera_only && s.camera.is_empty() {
                    "点击选择摄像头"
                } else {
                    pic.error.unwrap_or(if camera_only {
                        "正在打开摄像头…"
                    } else {
                        "正在加载画面…"
                    })
                };
                paint_label(
                    &p,
                    area.center(),
                    Align2::CENTER_CENTER,
                    status,
                    FontId::proportional(12.),
                    WHITE,
                );
            }
            if self.recording || !s.overlay() || !s.live_preview {
                return None;
            }
            let camera = &self.webcam;
            let waiting = if s.camera.is_empty() {
                "选择摄像头"
            } else if camera.error.is_some() {
                "重新选择"
            } else {
                "连接中…"
            };
            let inset = if let Some(t) = &camera.texture {
                let fraction = if s.own_camera {
                    0.25
                } else {
                    s.pip_width as f32 / video_width(s)
                };
                let width = (frame.width() * fraction).clamp(42., (frame.width() * 0.8).max(42.));
                let size = Vec2::new(width, width * HEIGHT as f32 / WIDTH as f32);
                let inside = if frame.width() >= 60. && frame.height() >= 40. {
                    frame
                } else {
                    area
                };
                let pip = corner(inside, size, s.pip_pos, (inside.width() * 0.012).max(4.));
                let pip = fit(pip, t.size_vec2());
                egui::Image::from_texture(t).rounding(3.).paint_at(ui, pip);
                pip
            } else {
                let pip = corner(area, Vec2::new(78., 24.), s.pip_pos, 5.);
                p.rect_filled(pip, 4., rgb(0x20354e));
                glyph(ui, middle(pip, pip.left() + 5., 15., 15.), 41, 12., WHITE);
                label_mid(
                    &p,
                    pip.left_center() + Vec2::new(22., 0.),
                    waiting,
                    10.5,
                    WHITE,
                );
                pip
            };
            p.rect_stroke(inset, 3.5, Stroke::new(1_f32, WHITE));
            Some(inset)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn window_preview_never_falls_back_to_desktop() {
            let mut s = Settings {
                mode: 2,
                window: "Unselected".into(),
                ..Default::default()
            };
            assert!(Target::selected(&s).is_none());
            s.window_id = Some(desktop::WindowId {
                hwnd: 0,
                pid: std::process::id(),
            });
            let mut buffer = None;
            assert!(Target::selected(&s).unwrap().frame(&mut buffer).is_err());
            assert!(buffer.is_none());
            s.mode = 4;
            assert!(Target::selected(&s).is_none());
        }
        #[test]
        fn preview_fits_portrait_and_four_webcam_corners() {
            let r = egui::Rect::from_min_size(egui::pos2(31., 12.), Vec2::new(176., 96.));
            let portrait = fit(r, Vec2::new(1080., 1920.));
            assert_eq!(portrait.size(), Vec2::new(54., 96.));
            for i in 0..4 {
                let inset = corner(r, Vec2::new(44., 25.), i, 5.);
                assert!(r.contains_rect(inset));
                assert_eq!(inset.left() == r.left() + 5., i % 2 == 0);
                assert_eq!(inset.top() == r.top() + 5., i < 2);
            }
        }
        #[test]
        fn preview_pipe_keeps_only_the_latest_complete_rgb_frame() {
            let mut raw = vec![0u8; WIDTH * HEIGHT * 3 * 2 + 12];
            raw[WIDTH * HEIGHT * 3..].fill(172);
            let frames = Frames::default();
            frames
                .reader(std::io::Cursor::new(raw), false)
                .join()
                .unwrap();
            let frame = frames.take().unwrap().unwrap();
            assert_eq!(frame.size, [WIDTH, HEIGHT]);
            assert_eq!(frame.pixels[0], Color32::from_rgb(172, 172, 172));
            assert!(frames.take().is_none());
        }
        #[test]
        fn screen_and_separate_camera_outputs_keep_distinct_mappings() {
            for (pip, preview) in [(false, true), (true, true), (false, false)] {
                let s = Settings {
                    live_preview: preview,
                    pip,
                    own_camera: pip,
                    pip_pos: 3,
                    ..Settings::default()
                };
                let root = Path::new(env!("CARGO_MANIFEST_DIR"));
                let mut c = Command::new(root.join("bin/ffmpeg.exe"));
                c.creation_flags(0x08000000).args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=red:s=640x360:r=30:d=0.5",
                ]);
                effects::configure(&mut c, &s, root, "scale=640:360", true).unwrap();
                c.args(["-frames:v", "6", "-f", "null", "-"]);
                if pip {
                    c.args(["-map", "1:v:0", "-frames:v", "6", "-f", "null", "-"]);
                }
                if preview {
                    c.args(["-map", "[preview]", "-frames:v", "1"]);
                    output(&mut c);
                }
                let frame = media::run(&mut c).unwrap();
                if preview {
                    assert_eq!(frame.len(), WIDTH * HEIGHT * 3);
                    let corner = (HEIGHT - 30) * WIDTH * 3 + (WIDTH - 50) * 3;
                    assert_eq!(frame[corner + 1] > 120, pip);
                } else {
                    assert!(frame.is_empty());
                }
            }
        }
    }
}

mod media {
    use super::*;

    static ENGINE: OnceLock<PathBuf> = OnceLock::new();

    // A standalone copy can run without an installation or a system PATH entry.
    pub struct Engine(Option<PathBuf>);
    impl Engine {
        pub fn prepare() -> std::io::Result<Self> {
            let local = app_dir().join("bin/ffmpeg.exe");
            let (bin, temporary) = if local.is_file() {
                (local, None)
            } else {
                let dir = std::env::temp_dir().join(format!(
                    "ScreenStudio-{}-{}",
                    std::process::id(),
                    stamp()
                ));
                fs::create_dir(&dir)?;
                let path = dir.join("ffmpeg.exe");
                fs::write(&path, include_bytes!("../bin/ffmpeg.exe"))?;
                (path, Some(dir))
            };
            ENGINE.set(bin).expect("FFmpeg 已就绪");
            Ok(Self(temporary))
        }
    }
    impl Drop for Engine {
        fn drop(&mut self) {
            if let Some(path) = &self.0 {
                let _ = fs::remove_file(path.join("ffmpeg.exe"));
                let _ = fs::remove_dir(path);
            }
        }
    }
    pub fn cmd() -> Command {
        let mut c = Command::new(ENGINE.get().expect("FFmpeg 尚未就绪"));
        c.creation_flags(0x08000000);
        c
    }
    pub fn stamp() -> String {
        chrono::Local::now()
            .format("%Y-%m-%d %H-%M-%S-%3f")
            .to_string()
    }
    pub fn run(c: &mut Command) -> Result<Vec<u8>, String> {
        let o = c.output().map_err(|e| e.to_string())?;
        if o.status.success() {
            Ok(o.stdout)
        } else {
            Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
        }
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Encoder {
        Amd,
        Nvidia,
        Intel,
        Cpu,
    }
    impl Encoder {
        pub fn name(self) -> &'static str {
            match self {
                Self::Amd => "AMD AMF",
                Self::Nvidia => "NVIDIA NVENC",
                Self::Intel => "Intel QSV",
                Self::Cpu => "x264",
            }
        }
        pub fn apply(self, c: &mut Command, quality: u32, exact_odd: bool) {
            let qp = (51 - quality * 45 / 100).to_string();
            match self {
                Self::Amd => c.args([
                    "-c:v",
                    "h264_amf",
                    "-usage",
                    "lowlatency",
                    "-quality",
                    "speed",
                    "-rc",
                    "cqp",
                    "-qp_i",
                    &qp,
                    "-qp_p",
                    &qp,
                    "-max_b_frames",
                    "0",
                ]),
                Self::Nvidia => c.args([
                    "-c:v",
                    "h264_nvenc",
                    "-preset",
                    "p3",
                    "-tune",
                    "ll",
                    "-rc",
                    "constqp",
                    "-qp",
                    &qp,
                ]),
                Self::Intel => c.args([
                    "-c:v",
                    "h264_qsv",
                    "-preset",
                    "veryfast",
                    "-global_quality",
                    &qp,
                    "-async_depth",
                    "2",
                ]),
                Self::Cpu => c.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-crf",
                    &qp,
                ]),
            };
            c.args([
                "-bf",
                "0",
                "-g",
                "150",
                "-pix_fmt",
                match self {
                    Self::Cpu if exact_odd => "yuv444p",
                    Self::Cpu => "yuv420p",
                    _ => "nv12",
                },
            ]);
        }
        pub fn detect() -> Self {
            static CHOICE: OnceLock<Encoder> = OnceLock::new();
            *CHOICE.get_or_init(|| {
                for encoder in [Self::Amd, Self::Nvidia, Self::Intel] {
                    let mut probe = cmd();
                    probe.args([
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        "color=s=1280x720:r=30:d=0.1",
                        "-frames:v",
                        "2",
                    ]);
                    encoder.apply(&mut probe, 80, false);
                    if run(probe.args(["-f", "null", "-"])).is_ok() {
                        return encoder;
                    }
                }
                Self::Cpu
            })
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Source {
        Dxgi,
        Gdi,
        Camera,
        Pattern,
        Follow,
    }
    impl Source {
        pub fn select(s: &Settings) -> Self {
            match s.mode {
                3 => Self::Camera,
                0 if s.follows() => Self::Follow,
                0 | 1 if !s.fast_capture => Self::Gdi,
                1 if !s.monitor.is_empty() => Self::Gdi,
                2 => Self::Gdi,
                0 => {
                    let [x, y, w, h] = s.rect;
                    let (sw, sh) = unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) };
                    if x >= 0 && y >= 0 && x.saturating_add(w) <= sw && y.saturating_add(h) <= sh {
                        Self::Dxgi
                    } else {
                        Self::Gdi
                    }
                }
                _ => Self::Dxgi,
            }
        }
        pub fn name(self) -> &'static str {
            match self {
                Self::Dxgi => "DXGI",
                Self::Gdi => "GDI",
                Self::Camera => "摄像头",
                Self::Pattern => "测试画面",
                Self::Follow => "追随鼠标",
            }
        }
        pub fn input(self, s: &Settings, c: &mut Command, screenshot: bool) -> Result<(), String> {
            s.validate(screenshot)?;
            let fps = s.fps.to_string();
            let visible = if screenshot { s.photo_cursor } else { s.cursor };
            let cursor = if visible { "1" } else { "0" };
            let [x, y, w, h] = s.rect;
            match (self, s.mode) {
                (Self::Follow, 0) if s.follows() => {
                    let [w, h] = s.follow_size;
                    c.args([
                        "-f",
                        "rawvideo",
                        "-pixel_format",
                        "bgra",
                        "-framerate",
                        &fps,
                        "-video_size",
                        &format!("{w}x{h}"),
                        "-i",
                        "pipe:0",
                    ]);
                }
                (Self::Camera, 3) => {
                    c.args([
                        "-f",
                        "dshow",
                        "-framerate",
                        &fps,
                        "-i",
                        &format!("video={}", s.camera),
                    ]);
                }
                (Self::Gdi, 2) => {
                    c.args(["-f", "gdigrab", "-framerate", &fps, "-draw_mouse", cursor]);
                    if let Some([x, y, w, h]) = s.window_crop {
                        c.args([
                            "-offset_x",
                            &x.to_string(),
                            "-offset_y",
                            &y.to_string(),
                            "-video_size",
                            &format!("{w}x{h}"),
                        ]);
                    }
                    let input = match s.window_id {
                        Some(id) => format!("hwnd={}", id.hwnd as usize),
                        None => format!("title={}", s.window),
                    };
                    c.arg("-i").arg(input);
                }
                (Self::Gdi, 0 | 1) => {
                    let (x, y, w, h) = if s.follows() {
                        let [x, y, w, h] = follow::area(s.follow_size).ok_or("鼠标位置不可用")?;
                        (x, y, w, h)
                    } else if s.mode == 0 {
                        (x, y, w, h)
                    } else {
                        {
                            let [x, y, w, h] = desktop::screen(&s.monitor)?;
                            (x, y, w, h)
                        }
                    };
                    c.args([
                        "-f",
                        "gdigrab",
                        "-framerate",
                        &fps,
                        "-draw_mouse",
                        cursor,
                        "-offset_x",
                        &x.to_string(),
                        "-offset_y",
                        &y.to_string(),
                        "-video_size",
                        &format!("{w}x{h}"),
                        "-i",
                        "desktop",
                    ]);
                }
                (Self::Dxgi, 0 | 1) => {
                    let mut filter = format!(
                        "ddagrab=output_idx=0:framerate={fps}:draw_mouse={cursor}:dup_frames=1"
                    );
                    if s.mode == 0 {
                        filter.push_str(&format!(":offset_x={x}:offset_y={y}:video_size={w}x{h}"));
                    }
                    filter.push_str(",hwdownload,format=bgra");
                    c.args(["-f", "lavfi", "-i", &filter]);
                }
                (Self::Pattern, 0 | 1) => {
                    c.args([
                        "-f",
                        "lavfi",
                        "-i",
                        &format!("testsrc2=size={w}x{h}:rate={fps},realtime"),
                    ]);
                }
                _ => return Err("录制目标与采集方式不匹配".into()),
            }
            Ok(())
        }
    }

    pub fn screenshot(mut s: Settings) -> Result<PathBuf, String> {
        s.resolve_window()?;
        s.validate(true)?;
        let ext = match s.image.as_str() {
            "JPEG" => "jpg",
            "BMP" => "bmp",
            _ => "png",
        };
        let dir = s.directory(1);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let out = dir.join(s.filename(1, &stamp(), ext));
        let mut c = cmd();
        c.args(["-n", "-v", "error"]);
        let source = if s.mode == 3 {
            Source::Camera
        } else {
            Source::Gdi
        };
        source.input(&s, &mut c, true)?;
        if s.photo_logo {
            c.arg("-i").arg(&s.logo_path).args([
                "-filter_complex",
                &effects::logo_filter(&s, 1, "0:v"),
                "-map",
                "[marked]",
            ]);
        }
        if ext == "jpg" {
            let q = 2 + (100 - s.jpeg_quality.clamp(20, 100)) * 29 / 80;
            c.args(["-q:v", &q.to_string()]);
        }
        run(c.args(["-frames:v", "1", "-update", "1"]).arg(&out))?;
        Ok(out)
    }

    #[derive(Clone, Copy)]
    pub struct Plan {
        pub source: Source,
        pub encoder: Encoder,
    }
    pub struct Video {
        follow: Option<follow::Feed>,
        child: Child,
        count: Arc<AtomicU64>,
        progress: thread::JoinHandle<()>,
        thumbnails: Option<thread::JoinHandle<()>>,
        pub plan: Plan,
        pub origin: u64,
        log: PathBuf,
        path: PathBuf,
    }
    fn first_timestamp(log: &Path, fallback: u64) -> u64 {
        // The live demuxer reports the first packet's wall time. Convert once to QPC.
        let Some(first) = fs::read_to_string(log).ok().and_then(|text| {
            text.split_once("start: ")?
                .1
                .split(',')
                .next()?
                .trim()
                .parse::<f64>()
                .ok()
        }) else {
            return fallback;
        };
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let clock = audio::now();
        let age = wall - first;
        if (0.0..15.0).contains(&age) {
            clock
                .saturating_sub((age * 10_000_000.) as u64)
                .max(fallback)
        } else {
            fallback
        }
    }
    fn tail(log: &Path) -> String {
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty() && !l.starts_with("Conversion failed"))
            .unwrap_or("未收到视频帧")
            .to_string()
    }
    #[test]
    fn encode_selected_pixels_without_resampling() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin/ffmpeg.exe");
        let dir = std::env::temp_dir().join(format!("ScreenStudio-test-{}", stamp()));
        fs::create_dir_all(&dir).unwrap();
        for (w, h) in [(1919, 110), (1917, 122), (121, 1917), (1280, 720)] {
            let s = Settings {
                mode: 0, rect: [0, 0, w, h], following: false, size: "1080p".into(),
                live_preview: true, pip: false, logo: false, caption_on: false, ..Settings::default()
            };
            let path = dir.join(format!("{w}x{h}.mp4"));
            let mut c = Command::new(&bin);
            c.args(["-v", "error", "-f", "lavfi", "-i",
                    &format!("testsrc=size={w}x{h}:rate=30:duration=0.5,format=bgra")]);
            effects::configure(&mut c, &s, &dir, &scale(&s), false).unwrap();
            Encoder::Cpu.apply(&mut c, 80, s.exact_odd_size());
            c.arg(&path).args(["-map", "[preview]"]);
            liveview::output(&mut c);
            let output = c.output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert!(!output.stdout.is_empty());
            let checked = Command::new(&bin).args(["-hide_banner", "-i"]).arg(&path)
                .args(["-f", "null", "-"]).output().unwrap();
            let log = String::from_utf8_lossy(&checked.stderr);
            assert!(checked.status.success() && log.lines().any(|l| l.contains("Video: h264") && l.contains(&format!("{w}x{h} "))), "{log}");
            fs::remove_file(path).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }

    fn scale(s: &Settings) -> String {
        if s.selection_size().is_some() {
            return "setsar=1".into();
        }
        let [w, h] = s.custom.map(|n| n.clamp(2, 8192) / 2 * 2);
        match s.size.as_str() {
            "适合高度"=>return format!("scale=-2:{h}:flags=fast_bilinear"),
            "适合宽度"=>return format!("scale={w}:-2:flags=fast_bilinear"),
            "自定义"=>return format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1"),
            "480p"=>"scale=-2:480:flags=fast_bilinear",
            "720p" => "scale=-2:720:flags=fast_bilinear",
            "1440p"=>"scale=-2:1440:flags=fast_bilinear",
            "2160p"=>"scale=-2:2160:flags=fast_bilinear",
            "1080p" => "scale=-2:1080:flags=fast_bilinear",
            "1/2 屏幕" => "scale=trunc(iw/4)*2:trunc(ih/4)*2:flags=fast_bilinear",
            _ => "scale=trunc(iw/2)*2:trunc(ih/2)*2",
        }.to_string()
    }
    impl Video {
        pub fn start(
            s: &mut Settings,
            dir: &Path,
            index: usize,
            previous: Option<Plan>,
            pattern: bool,
            frames: &liveview::Frames,
        ) -> Result<Self, String> {
            if let Some(plan) = previous {
                return Self::spawn(s, dir, index, plan, frames);
            }
            let source = if pattern {
                Source::Pattern
            } else {
                Source::select(s)
            };
            // 4:2:0 requires even dimensions. x264 4:4:4 retains the last row and column.
            let encoder = match s.encoder {
                _ if s.exact_odd_size() => Encoder::Cpu,
                1 => Encoder::Cpu,
                2 => Encoder::Amd,
                3 => Encoder::Nvidia,
                4 => Encoder::Intel,
                _ => Encoder::detect(),
            };
            let mut plans = vec![Plan { source, encoder }];
            if encoder != Encoder::Cpu {
                plans.push(Plan {
                    source,
                    encoder: Encoder::Cpu,
                });
            }
            if source == Source::Dxgi {
                plans.push(Plan {
                    source: Source::Gdi,
                    encoder,
                });
                if encoder != Encoder::Cpu {
                    plans.push(Plan {
                        source: Source::Gdi,
                        encoder: Encoder::Cpu,
                    });
                }
            }
            let fallback = *plans.last().unwrap();
            let mut err = String::new();
            for plan in plans {
                match Self::spawn(s, dir, index, plan, frames) {
                    Ok(v) => return Ok(v),
                    Err(e) => err = e,
                }
            }
            if s.live_preview {
                // Preserve a working recording even if the optional output fails.
                s.live_preview = false;
                let video = Self::spawn(s, dir, index, fallback, frames)?;
                frames.put(Err("预览不可用，仍在录制"));
                return Ok(video);
            }
            Err(err)
        }

        fn spawn(
            s: &Settings,
            dir: &Path,
            index: usize,
            plan: Plan,
            frames: &liveview::Frames,
        ) -> Result<Self, String> {
            let Plan { source, encoder } = plan;
            let path = dir.join(format!("part{index}.mp4"));
            let log = dir.join(format!("encoder{index}-{:?}-{:?}.log", source, encoder));
            let mut c = cmd();
            c.args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "info",
                "-nostats",
                "-stats_period",
                "0.08",
                "-progress",
                "pipe:2",
            ]);
            c.args(["-use_wallclock_as_timestamps", "1"]);
            c.current_dir(dir);
            source.input(s, &mut c, false)?;
            if s.priority {
                c.creation_flags(0x08008000);
            }
            effects::configure(&mut c, s, dir, &scale(s), source == Source::Pattern)?;
            c.args(["-an", "-r", &s.fps.to_string(), "-fps_mode", "cfr"]);
            encoder.apply(&mut c, s.quality, s.exact_odd_size());
            c.args([
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-frag_duration",
                "500000",
                "-flush_packets",
                if s.cache { "0" } else { "1" },
            ]);
            c.arg(&path);
            if s.overlay() && s.own_camera {
                c.args([
                    "-map",
                    "1:v:0",
                    "-an",
                    "-vf",
                    "setpts=PTS-STARTPTS,scale=trunc(iw/2)*2:trunc(ih/2)*2",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+frag_keyframe+empty_moov+default_base_moof",
                    "-frag_duration",
                    "500000",
                ])
                .arg(dir.join(format!("camera{index}.mp4")));
            }
            if s.live_preview {
                c.args(["-map", "[preview]"]);
                liveview::output(&mut c);
            }
            let mut log_file = fs::File::create(&log).map_err(|e| e.to_string())?;
            c.stdin(Stdio::piped())
                .stdout(if s.live_preview {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stderr(Stdio::piped());
            let fallback = audio::now();
            let mut child = c.spawn().map_err(|e| format!("录制引擎启动失败，{e}"))?;
            let follow = (source == Source::Follow)
                .then(|| follow::Feed::start(s, child.stdin.take().unwrap()));
            let thumbnails = child.stdout.take().map(|pipe| frames.reader(pipe, false));
            let stderr = child.stderr.take().unwrap();
            let count = Arc::new(AtomicU64::new(0));
            let latest = count.clone();
            // Binary RGB travels alone on stdout. Separate progress blocks from
            // diagnostics on stderr, keeping the demuxer's first timestamp.
            let progress = thread::spawn(move || {
                let mut metrics = false;
                for bytes in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                    let line = String::from_utf8_lossy(&bytes);
                    if let Some(n) = line
                        .strip_prefix("frame=")
                        .and_then(|v| v.trim().parse().ok())
                    {
                        latest.store(n, Ordering::Relaxed);
                        metrics = true;
                    } else if line.starts_with("progress=") {
                        metrics = false;
                    } else if !metrics {
                        let _ = writeln!(log_file, "{line}");
                    }
                }
            });
            let mut v = Self {
                follow,
                child,
                count,
                progress,
                thumbnails,
                plan,
                origin: fallback,
                log,
                path,
            };
            let wait = Instant::now();
            while v.count.load(Ordering::Relaxed) == 0 {
                if v.exited()? {
                    let _ = v.progress.join();
                    let hint = match source {
                        _ if s.overlay() => "请检查画中画摄像头是否被占用",
                        Source::Camera => "请检查摄像头及所选帧率",
                        Source::Gdi if s.mode == 2 => "请重新选择窗口",
                        _ => "视频采集启动失败",
                    };
                    return Err(format!("{hint}，{}", tail(&v.log)));
                }
                if wait.elapsed() > Duration::from_secs(8) {
                    let _ = v.child.kill();
                    let _ = v.child.wait();
                    return Err("等待视频首帧超时".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
            v.origin = first_timestamp(&v.log, fallback);
            Ok(v)
        }

        pub fn exited(&mut self) -> Result<bool, String> {
            self.child
                .try_wait()
                .map(|s| s.is_some())
                .map_err(|e| e.to_string())
        }
        pub fn interrupt_for_test(&mut self) {
            let _ = self.child.kill();
        }
        pub fn request_stop(&mut self) {
            if let Some(feed) = &self.follow {
                feed.stop();
            }
            if let Some(mut stdin) = self.child.stdin.take() {
                let _ = stdin.write_all(b"q\n");
            }
        }
        pub fn finish(mut self, interrupted: bool) -> Result<(u64, Option<String>), String> {
            let wait = Instant::now();
            while !self.exited()? {
                if wait.elapsed() >= Duration::from_secs(5) {
                    let _ = self.child.kill();
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            let status = self.child.wait().map_err(|e| e.to_string())?;
            let _ = self.progress.join();
            if let Some(reader) = self.thumbnails {
                let _ = reader.join();
            }
            let feed_error = self.follow.take().and_then(|f| f.finish().err());
            let count = self.count.load(Ordering::Relaxed);
            if !interrupted && status.success() && count > 0 {
                return Ok((count, feed_error));
            }

            // Remux any complete MP4 fragments left by an interrupted encoder.
            let recovered = self.path.with_extension("recovered.mp4");
            let result = run(cmd()
                .args([
                    "-v",
                    "error",
                    "-nostats",
                    "-progress",
                    "pipe:1",
                    "-fflags",
                    "+discardcorrupt",
                    "-i",
                ])
                .arg(&self.path)
                .args(["-map", "0:v:0", "-c:v", "copy"])
                .arg(&recovered));
            if let Ok(output) = result {
                let frames = String::from_utf8_lossy(&output)
                    .lines()
                    .rev()
                    .find_map(|l| l.strip_prefix("frame=")?.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if frames > 0 {
                    fs::rename(&recovered, &self.path).map_err(|e| e.to_string())?;
                    return Ok((frames, Some("编码中断，已恢复可读取的画面".into())));
                }
            }
            Err(format!("当前片段未完成，{}", tail(&self.log)))
        }
    }

    fn add_track(
        c: &mut Command,
        dir: &Path,
        stem: &str,
        ext: &str,
        parts: usize,
    ) -> Result<(), String> {
        if parts == 1 {
            c.arg("-i").arg(dir.join(format!("{stem}0.{ext}")));
        } else {
            // Only generated filenames enter the manifest. Its parent can contain quotes or Unicode.
            let list = dir.join(format!("{stem}.txt"));
            let entries = (0..parts)
                .map(|i| format!("file '{stem}{i}.{ext}'\n"))
                .collect::<String>();
            fs::write(&list, entries).map_err(|e| e.to_string())?;
            c.args(["-f", "concat", "-safe", "1", "-i"]).arg(list);
        }
        Ok(())
    }

    fn audio_map(c: &mut Command, s: &Settings, start: usize) {
        let gain = |i: usize| s.volumes[i] as f32 / 100.;
        let noise = if s.denoise {
            "highpass=f=80,afftdn=nf=-30,"
        } else {
            ""
        };
        if s.mic && s.sound {
            let graph=format!("[{start}:a]volume={}[sys];[{}:a]{noise}volume={}[mic];[sys][mic]amix=inputs=2:duration=longest:normalize=0,alimiter=limit=0.96:level=0:latency=1[a]",gain(0),start+1,gain(1));
            c.args(["-filter_complex", &graph, "-map", "[a]"]);
        } else if s.mic || s.sound {
            let cleanup = if s.mic { noise } else { "" };
            c.args([
                "-map",
                &format!("{start}:a:0"),
                "-af",
                &format!("{cleanup}volume={}", gain(usize::from(s.mic))),
            ]);
        }
    }
    pub fn save_sound(s: &Settings, dir: &Path, parts: usize, output: &Path) -> Result<(), String> {
        let folder = s.directory(2);
        fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
        let side = folder
            .join(output.file_name().unwrap())
            .with_extension(if s.wav { "wav" } else { "m4a" });
        let mut c = cmd();
        c.args(["-n", "-v", "error"]);
        if s.wav {
            for (label, _) in s.tracks() {
                add_track(&mut c, dir, label, "wav", parts)?;
            }
            audio_map(&mut c, s, 0);
            c.args([
                "-ar",
                &s.audio_rate.to_string(),
                "-ac",
                &s.channels.to_string(),
                "-c:a",
                "pcm_s16le",
                "-rf64",
                "auto",
            ]);
        } else {
            c.arg("-i")
                .arg(output)
                .args(["-map", "0:a:0", "-c:a", "copy"]);
        }
        run(c.arg(side))?;
        Ok(())
    }
    pub fn save_camera(dir: &Path, parts: usize, output: &Path) -> Result<(), String> {
        let mut c = cmd();
        c.args(["-n", "-v", "error"]);
        add_track(&mut c, dir, "camera", "mp4", parts)?;
        let name = format!(
            "{} Camera.mp4",
            output.file_stem().unwrap().to_string_lossy()
        );
        run(c
            .args(["-c:v", "copy", "-movflags", "+faststart"])
            .arg(output.with_file_name(name)))?;
        Ok(())
    }
    pub fn mux(
        s: &Settings,
        dir: &Path,
        parts: usize,
        output: &Path,
        encoder: Encoder,
    ) -> Result<(), String> {
        if parts == 0 {
            return Err("没有可保存的录制片段".into());
        }
        let video = s.mode != 4;
        let mut c = cmd();
        c.args(["-n", "-hide_banner", "-v", "error"]);
        if video {
            add_track(&mut c, dir, "part", "mp4", parts)?;
        }
        for (label, _) in s.tracks() {
            add_track(&mut c, dir, label, "wav", parts)?;
        }
        c.current_dir(dir);
        if video {
            c.args(["-map", "0:v:0"]);
            if dir.join("clicks.ass").is_file() {
                c.args(["-vf", "ass=clicks.ass"]);
                encoder.apply(&mut c, s.quality, s.exact_odd_size());
            } else {
                c.args(["-c:v", "copy"]);
            }
        }
        let tracks = s.tracks().count();
        let start = usize::from(video);
        audio_map(&mut c, s, start);
        if tracks > 0 {
            c.args([
                "-c:a",
                "aac",
                "-ar",
                &s.audio_rate.to_string(),
                "-ac",
                &s.channels.to_string(),
                "-b:a",
                &format!("{}k", s.bitrate),
            ]);
        }
        if s.extension() != "avi" {
            c.args(["-movflags", "+faststart"]);
        }
        let staged = dir.join(format!("export.{}", s.extension()));
        run(c.arg(&staged))?;
        fs::rename(&staged, output).map_err(|e| e.to_string())
    }
}

mod recording {
    use super::*;
    use media::{Plan, Video};

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    pub enum Action {
        Pause,
        Resume,
        Stop,
        Enable(usize),
        TestInterrupt,
    }
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    pub enum Phase {
        Starting,
        Recording,
        Pausing,
        Paused,
        Saving,
    }
    impl Phase {
        pub fn label(self) -> &'static str {
            match self {
                Self::Starting => "正在启动",
                Self::Recording => "正在录制",
                Self::Pausing => "正在暂停",
                Self::Paused => "已暂停",
                Self::Saving => "正在保存",
            }
        }
    }

    struct Update {
        phase: Phase,
        elapsed: Duration,
        info: String,
    }
    pub struct Saved {
        pub path: PathBuf,
        pub warning: Option<String>,
    }
    pub struct Recorder {
        pub frames: liveview::Frames,
        pub enabled: Arc<AtomicU64>,
        pub size: Arc<AtomicU64>,
        pub muted: Arc<AtomicU64>,
        levels: Arc<[AtomicU64; 2]>,
        commands: mpsc::Sender<Action>,
        updates: mpsc::Receiver<Update>,
        worker: thread::JoinHandle<Result<Saved, String>>,
        pub phase: Phase,
        pub info: String,
        elapsed: Duration,
        updated: Instant,
    }
    impl Recorder {
        pub fn start(mut s: Settings, pattern: bool) -> Result<Self, String> {
            s.resolve_window()?;
            s.validate(false)?;
            let (commands, rx) = mpsc::channel();
            let (tx, updates) = mpsc::channel();
            let levels = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
            let sensors = levels.clone();
            let muted = Arc::new(AtomicU64::new(0));
            let mute_mask = muted.clone();
            let size = Arc::new(AtomicU64::new(0));
            let byte_count = size.clone();
            let enabled = Arc::new(AtomicU64::new((s.sound as u64) | ((s.mic as u64) << 1)));
            let attached = enabled.clone();
            let frames = liveview::Frames::default();
            let preview = frames.clone();
            let worker = thread::spawn(move || {
                let _com = audio::Apartment::enter()?;
                let mut session = Session::new(
                    s, pattern, rx, tx, sensors, mute_mask, byte_count, attached, preview,
                )?;
                session.run()
            });
            Ok(Self {
                frames,
                enabled,
                size,
                muted,
                levels,
                commands,
                updates,
                worker,
                phase: Phase::Starting,
                info: String::new(),
                elapsed: Duration::ZERO,
                updated: Instant::now(),
            })
        }
        pub fn sound_active(&self, i: usize) -> bool {
            self.enabled.load(Ordering::Relaxed) & !self.muted.load(Ordering::Relaxed) & (1 << i)
                != 0
        }
        pub fn join_source(&self, i: usize) {
            let _ = self.commands.send(Action::Enable(i));
        }
        pub fn level(&self, i: usize) -> f32 {
            if self.phase != Phase::Recording {
                return 0.;
            }
            self.levels[i].load(Ordering::Relaxed) as f32 / 1000.
        }
        pub fn seconds(&self) -> u64 {
            (self.elapsed
                + if self.phase == Phase::Recording {
                    self.updated.elapsed()
                } else {
                    Duration::ZERO
                })
            .as_secs()
        }
        pub fn update(&mut self) -> bool {
            let mut changed = false;
            while let Ok(status) = self.updates.try_recv() {
                if self.phase == Phase::Saving && status.phase != Phase::Saving {
                    continue;
                }
                self.phase = status.phase;
                self.elapsed = status.elapsed;
                self.info = status.info;
                self.updated = Instant::now();
                changed = true;
            }
            changed
        }
        pub fn action(&mut self, command: Action) {
            let phase = match command {
                Action::Pause if self.phase == Phase::Recording => Phase::Pausing,
                Action::Resume if self.phase == Phase::Paused => Phase::Starting,
                Action::Stop | Action::TestInterrupt if self.phase != Phase::Saving => {
                    Phase::Saving
                }
                _ => return,
            };
            self.elapsed = Duration::from_secs(self.seconds());
            self.phase = phase;
            let _ = self.commands.send(command);
        }
        pub fn done(&self) -> bool {
            self.worker.is_finished()
        }
        pub fn join(self) -> Result<Saved, String> {
            self.worker
                .join()
                .map_err(|_| "录制线程异常退出，请保留输出目录中的 .session 文件夹".to_string())?
        }
    }

    enum Mic<T> {
        Ready(T),
        Skipped(&'static str),
    }

    fn microphone<T>(
        s: &Settings,
        parts: usize,
        blocked: bool,
        open: impl FnOnce() -> Result<T, Box<dyn std::error::Error>>,
    ) -> Result<Mic<T>, String> {
        let reason = if blocked {
            MIC_HOST_NOTICE
        } else {
            match open() {
                Ok(input) => return Ok(Mic::Ready(input)),
                Err(e)
                    if e.downcast_ref::<windows_core::Error>().is_some_and(|err| {
                        err.code() == windows::Win32::Foundation::E_ACCESSDENIED
                    }) =>
                {
                    MIC_DENIED
                }
                Err(e) => return Err(format!("麦克风启动失败，{e}")),
            }
        };
        // Only drop the track before recording starts. On resume, preserve the
        // earlier microphone audio. A mic-only recording has no fallback.
        if parts == 0 && s.mic && (s.mode != 4 || s.sound) {
            Ok(Mic::Skipped(reason))
        } else {
            Err(reason.into())
        }
    }

    #[test]
    fn microphone_identity_and_access_failures() {
        let mut s = Settings {
            mode: 1,
            mic: true,
            sound: false,
            ..Default::default()
        };
        let refused = || -> Result<(), Box<dyn std::error::Error>> {
            Err(
                windows_core::Error::from_hresult(windows::Win32::Foundation::E_ACCESSDENIED)
                    .into(),
            )
        };
        assert!(matches!(
            microphone::<()>(&s, 0, true, || panic!("must not open the device")),
            Ok(Mic::Skipped(MIC_HOST_NOTICE))
        ));
        assert!(matches!(
            microphone(&s, 0, false, refused),
            Ok(Mic::Skipped(MIC_DENIED))
        ));
        assert!(matches!(
            microphone(&s, 0, false, || Ok(7)),
            Ok(Mic::Ready(7))
        ));
        assert!(microphone::<()>(&s, 0, false, || Err("disk full".into())).is_err());
        assert!(microphone(&s, 1, false, refused).is_err());
        s.mode = 4;
        assert!(microphone(&s, 0, false, refused).is_err());
        s.sound = true;
        assert!(matches!(
            microphone(&s, 0, false, refused),
            Ok(Mic::Skipped(MIC_DENIED))
        ));
        s.mic = false;
        assert!(microphone(&s, 0, false, refused).is_err());
    }

    struct Session {
        frames: liveview::Frames,
        mic_notice: Option<&'static str>,
        enabled: Arc<AtomicU64>,
        durations: Vec<Duration>,
        size: Arc<AtomicU64>,
        muted: Arc<AtomicU64>,
        bytes: u64,
        clicks: effects::Clicks,
        levels: Arc<[AtomicU64; 2]>,
        s: Settings,
        dir: PathBuf,
        output: PathBuf,
        parts: usize,
        elapsed: Duration,
        plan: Option<Plan>,
        pattern: bool,
        rx: mpsc::Receiver<Action>,
        tx: mpsc::Sender<Update>,
    }

    impl Session {
        fn new(
            s: Settings,
            pattern: bool,
            rx: mpsc::Receiver<Action>,
            tx: mpsc::Sender<Update>,
            levels: Arc<[AtomicU64; 2]>,
            muted: Arc<AtomicU64>,
            size: Arc<AtomicU64>,
            enabled: Arc<AtomicU64>,
            frames: liveview::Frames,
        ) -> Result<Self, String> {
            let kind = if s.mode == 4 { 2 } else { 0 };
            let base = s.directory(kind);
            fs::create_dir_all(&base).map_err(|e| format!("无法打开输出目录，{e}"))?;
            let id = stamp();
            let dir = base.join(format!(".session-{id}"));
            fs::create_dir(&dir).map_err(|e| e.to_string())?;
            let output = base.join(s.filename(kind, &id, s.extension()));
            Ok(Self {
                frames,
                mic_notice: None,
                enabled,
                durations: Vec::new(),
                size,
                muted,
                bytes: 0,
                clicks: effects::Clicks::default(),
                levels,
                s,
                dir,
                output,
                parts: 0,
                elapsed: Duration::ZERO,
                plan: None,
                pattern,
                rx,
                tx,
            })
        }
        fn notify(&self, phase: Phase, active: Duration) {
            let mut info = match self.plan {
                Some(p) => format!(
                    "{} · {} · {} FPS",
                    p.source.name(),
                    p.encoder.name(),
                    self.s.fps
                ),
                None if self.s.mode == 4 => "仅音频".into(),
                None => String::new(),
            };
            if let (Phase::Recording, Some(reason)) = (phase, self.mic_notice) {
                info = format!("未录入麦克风 · {reason}");
            }
            let _ = self.tx.send(Update {
                phase,
                elapsed: self.elapsed + active,
                info,
            });
        }

        fn run(&mut self) -> Result<Saved, String> {
            let mut warning = None;
            loop {
                self.notify(Phase::Starting, Duration::ZERO);
                match self.segment() {
                    Ok(Action::Pause) => {
                        self.notify(Phase::Paused, Duration::ZERO);
                        if !matches!(self.rx.recv(), Ok(Action::Resume)) {
                            break;
                        }
                    }
                    Ok(_) => break,
                    Err(e) => {
                        warning = Some(e);
                        break;
                    }
                }
            }
            self.notify(Phase::Saving, Duration::ZERO);
            if self.parts == 0 {
                if fs::remove_dir(&self.dir).is_ok() {
                    return Err(warning.unwrap_or("没有可保存的画面".into()));
                }
                return Err(format!(
                    "{}。工作目录 {}",
                    warning.unwrap_or("没有可保存的画面".into()),
                    self.dir.display()
                ));
            }
            self.clicks
                .write(&self.dir)
                .map_err(|e| format!("保存鼠标效果失败，{e}"))?;
            let encoder = self.plan.map_or(media::Encoder::Cpu, |plan| plan.encoder);
            let mut result = media::mux(&self.s, &self.dir, self.parts, &self.output, encoder);
            if result.is_err()
                && encoder != media::Encoder::Cpu
                && self.dir.join("clicks.ass").is_file()
            {
                let partial = self.dir.join(format!("export.{}", self.s.extension()));
                if partial.is_file() {
                    let _ = fs::rename(&partial, self.dir.join("unfinished.tmp"));
                }
                result = media::mux(
                    &self.s,
                    &self.dir,
                    self.parts,
                    &self.output,
                    media::Encoder::Cpu,
                );
            }
            result.map_err(|e| format!("保存失败，{e}。片段保留在 {}", self.dir.display()))?;
            if self.s.overlay() && self.s.own_camera {
                if let Err(e) = media::save_camera(&self.dir, self.parts, &self.output) {
                    warning = Some(format!("摄像头另存失败，{e}"));
                }
            }
            if self.s.save_audio && self.s.mode != 4 && self.s.tracks().count() > 0 {
                if let Err(e) = media::save_sound(&self.s, &self.dir, self.parts, &self.output) {
                    warning = Some(format!("{} 音频另存失败，{e}", warning.unwrap_or_default()));
                }
            }
            if warning.is_none() {
                if let Err(e) = fs::remove_dir_all(&self.dir) {
                    warning = Some(format!("临时文件清理失败，{e}"));
                }
            }
            Ok(Saved {
                path: self.output.clone(),
                warning: warning.or_else(|| {
                    self.mic_notice
                        .map(|reason| format!("未录入麦克风 · {reason}"))
                }),
            })
        }

        fn open_input(&mut self, mic: bool) -> Result<Option<audio::Input>, String> {
            if mic {
                let path = self.dir.join(format!("mic{}.wav", self.parts));
                return match microphone(&self.s, self.parts, outlook_context(), || {
                    audio::Input::open(&path, true, &self.s.endpoints[1], None)
                })? {
                    Mic::Ready(input) => {
                        self.mic_notice = None;
                        Ok(Some(input))
                    }
                    Mic::Skipped(reason) => {
                        self.s.mic = false;
                        self.enabled.fetch_and(!2, Ordering::Relaxed);
                        self.mic_notice = Some(reason);
                        Ok(None)
                    }
                };
            }
            let path = self.dir.join(format!("system{}.wav", self.parts));
            let process = self.s.audio_process()?;
            let device = if process.is_some() {
                "所选窗口音频"
            } else {
                "系统声音"
            };
            audio::Input::open(&path, false, &self.s.endpoints[0], process)
                .map(Some)
                .map_err(|e| format!("{device}启动失败，{e}"))
        }
        fn segment(&mut self) -> Result<Action, String> {
            let mut inputs = Vec::new();
            if !self.pattern {
                if self.s.sound {
                    inputs.extend(self.open_input(false)?);
                }
                if self.s.mic {
                    inputs.extend(self.open_input(true)?);
                }
            }
            let mut video = if self.s.mode == 4 {
                None
            } else {
                let v = Video::start(
                    &mut self.s,
                    &self.dir,
                    self.parts,
                    self.plan,
                    self.pattern,
                    &self.frames,
                )?;
                self.plan = Some(v.plan);
                Some(v)
            };
            let origin = video.as_ref().map_or_else(audio::now, |v| v.origin);
            let since_start = || Duration::from_nanos(audio::now().saturating_sub(origin) * 100);
            self.notify(Phase::Recording, since_start());
            let mut last_level = Instant::now();
            let mut silence = Instant::now();
            let mut last_size = Instant::now();
            if self.pattern && self.s.clicks {
                self.clicks.add(
                    self.elapsed + Duration::from_millis(500),
                    self.s.rect,
                    [430, 300],
                    self.s.colors[self.parts % 2],
                    32,
                );
            }
            let mut interrupted = false;
            let mut error = None;
            let action = 'record: loop {
                if let Some(v) = video.as_mut() {
                    match v.exited() {
                        Ok(false) => {}
                        result => {
                            interrupted = true;
                            error = Some(result.err().unwrap_or("编码器意外退出".into()));
                            break Action::Stop;
                        }
                    }
                }
                for input in &mut inputs {
                    let mute =
                        self.muted.load(Ordering::Relaxed) & (1 << usize::from(input.mic)) != 0;
                    input.muted = mute || (input.mic && self.s.mic_gated());
                    if let Err(e) = input.drain(origin) {
                        error = Some(format!("音频设备中断，{e}"));
                        break 'record Action::Stop;
                    }
                }
                if self.s.mode <= 2
                    && (self.s.clicks
                        || self.s.cursor_glow
                        || self.s.show_shortcuts
                        || self.s.click_sound.contains(&true))
                    && !self.pattern
                {
                    self.clicks.sample(&self.s, self.elapsed + since_start());
                }
                if last_level.elapsed() >= Duration::from_millis(70) {
                    for input in &mut inputs {
                        let i = usize::from(input.mic);
                        let peak = input.peak * self.s.volumes[i] as f32 / 100.;
                        if peak > 0.003 {
                            silence = Instant::now();
                        }
                        self.levels[i].store((peak.min(1.) * 1000.) as u64, Ordering::Relaxed);
                        input.peak = 0.;
                    }
                    last_level = Instant::now();
                }
                if self.s.idle_pause > 0
                    && since_start().as_secs() >= self.s.idle_pause as u64
                    && controls::idle() >= self.s.idle_pause
                {
                    break Action::Pause;
                }
                if self.s.silence_stop > 0
                    && !inputs.is_empty()
                    && silence.elapsed().as_secs() >= self.s.silence_stop as u64
                {
                    break Action::Stop;
                }
                if last_size.elapsed() >= Duration::from_millis(300) {
                    let size = fs::metadata(self.dir.join(format!("part{}.mp4", self.parts)))
                        .map_or(0, |m| m.len());
                    let aac = if self.s.sound || self.s.mic {
                        (self.elapsed + since_start()).as_secs() * self.s.bitrate as u64 * 125
                    } else {
                        0
                    };
                    self.size.store(self.bytes + size + aac, Ordering::Relaxed);
                    if self.s.max_mb > 0
                        && self.bytes + size + aac >= self.s.max_mb as u64 * 1048576
                    {
                        break Action::Stop;
                    }
                    last_size = Instant::now();
                }
                if self.s.stop_after > 0
                    && (self.elapsed + since_start()).as_secs() >= self.s.stop_after as u64
                {
                    break Action::Stop;
                }
                match self.rx.recv_timeout(Duration::from_millis(6)) {
                    Ok(Action::Enable(i)) => {
                        if self.pattern
                            || i > 1
                            || self.enabled.load(Ordering::Relaxed) & (1 << i) != 0
                        {
                            continue;
                        }
                        let mic = i == 1;
                        let label = if mic { "mic" } else { "system" };
                        let message = match self.open_input(mic).and_then(|input| {
                            let input = input.ok_or("麦克风不可用")?;
                            for (n, &duration) in self.durations.iter().enumerate() {
                                input
                                    .silence_part(
                                        &self.dir.join(format!("{label}{n}.wav")),
                                        duration,
                                    )
                                    .map_err(|e| e.to_string())?;
                            }
                            Ok(input)
                        }) {
                            Ok(input) => {
                                inputs.push(input);
                                if mic {
                                    self.s.mic = true;
                                } else {
                                    self.s.sound = true;
                                }
                                self.enabled.fetch_or(1 << i, Ordering::Relaxed);
                                if mic {
                                    "麦克风已开启".into()
                                } else {
                                    "系统声音已开启".into()
                                }
                            }
                            Err(e) => e,
                        };
                        let _ = self.tx.send(Update {
                            phase: Phase::Recording,
                            elapsed: self.elapsed + since_start(),
                            info: message,
                        });
                    }
                    Ok(Action::TestInterrupt) if self.pattern => {
                        if let Some(v) = &mut video {
                            v.interrupt_for_test();
                        }
                    }
                    Ok(action) => break action,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Action::Stop,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            };

            // End both live sources at the same boundary, before waiting for the encoder to flush.
            let mut duration = since_start();
            let phase = if action == Action::Pause {
                Phase::Pausing
            } else {
                Phase::Saving
            };
            self.notify(phase, duration);
            if let Some(v) = &mut video {
                v.request_stop();
            }
            for input in &mut inputs {
                if let Err(e) = input.stop(origin) {
                    error = Some(format!("音频设备停止时出错，{e}"));
                }
            }
            let mut usable = true;
            if let Some(v) = video {
                match v.finish(interrupted) {
                    Ok((frames, note)) => {
                        // Every CFR frame occupies precisely one interval in this segment.
                        duration = Duration::from_secs_f64(frames as f64 / self.s.fps as f64);
                        if note.is_some() {
                            error = note;
                        }
                    }
                    Err(e) => {
                        error = Some(e);
                        usable = false;
                    }
                }
            }
            for input in inputs {
                input
                    .finish(duration)
                    .map_err(|e| format!("写入音频失败，{e}"))?;
            }
            if self.pattern {
                for (label, mic) in self.s.tracks() {
                    let path = self.dir.join(format!("{label}{}.wav", self.parts));
                    audio::test_tone(&path, duration, if mic { 660. } else { 440. })
                        .map_err(|e| e.to_string())?;
                }
            }
            self.clicks
                .end_glow(((self.elapsed + duration).as_millis() / 10) as u64, &self.s);
            if usable && !duration.is_zero() {
                self.durations.push(duration);
                self.elapsed += duration;
                if self.s.mode != 4 {
                    self.bytes += fs::metadata(self.dir.join(format!("part{}.mp4", self.parts)))
                        .map_or(0, |m| m.len());
                }
                self.parts += 1;
            }
            if let Some(e) = error {
                return Err(e);
            }
            Ok(action)
        }
    }
}

#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    bg: Color32,
    panel: Color32,
    card: Color32,
    title: Color32,
    text: Color32,
    muted: Color32,
    line: Color32,
    border: Color32,
    window_edge: Color32,
    field: Color32,
    accent: Color32,
    selected: Color32,
    hover: Color32,
    positive: Color32,
    alert: Color32,
    danger: Color32,
    control: Color32,
}
const fn rgb(value: u32) -> Color32 {
    Color32::from_rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
}
const RECORD: Color32 = rgb(0xd6233f);
const WHITE: Color32 = Color32::WHITE;
const DAY: Palette = Palette {
    dark: false,
    bg: rgb(0xf5f7fb),
    panel: rgb(0xedf2f9),
    card: WHITE,
    title: rgb(0xf3f7fc),
    text: rgb(0x17253b),
    muted: rgb(0x50617a),
    line: rgb(0xe3e8f0),
    border: rgb(0xd7dfea),
    window_edge: rgb(0x8398b3),
    field: rgb(0xf7f9fc),
    accent: rgb(0x075fc8),
    selected: rgb(0xdcecff),
    hover: rgb(0xe7edf5),
    positive: rgb(0x007442),
    alert: rgb(0x995200),
    danger: rgb(0xc4233a),
    control: rgb(0x77879d),
};
const NIGHT: Palette = Palette {
    dark: true,
    bg: rgb(0x161b24),
    panel: rgb(0x191f2a),
    card: rgb(0x212936),
    title: rgb(0x1c2330),
    text: rgb(0xf2f6fc),
    muted: rgb(0xb6c4d7),
    line: rgb(0x333d4d),
    border: rgb(0x3c495b),
    window_edge: rgb(0x607793),
    field: rgb(0x293343),
    accent: rgb(0x87c1ff),
    selected: rgb(0x233f61),
    hover: rgb(0x323e50),
    positive: rgb(0x61e0ad),
    alert: rgb(0xffc76f),
    danger: rgb(0xff8998),
    control: rgb(0x90a4bd),
};
fn scheme(dark: bool) -> Palette {
    if dark {
        NIGHT
    } else {
        DAY
    }
}
fn surface(ui: &egui::Ui) -> Palette {
    scheme(ui.visuals().dark_mode)
}
fn window_stroke(ctx: &egui::Context, pal: Palette) -> Stroke {
    let scale = ctx.pixels_per_point();
    Stroke::new(scale.round().max(1.) / scale, pal.window_edge)
}
fn paint_window_edge(ctx: &egui::Context, pal: Palette) {
    // Solid pixel-aligned strips avoid blending a thin stroke into the panels.
    let edge = window_stroke(ctx, pal);
    let outer = ctx.screen_rect();
    let inner = outer.shrink(edge.width);
    let mut mesh = egui::Mesh::default();
    for strip in [
        outer.with_max_y(inner.top()),
        outer.with_min_y(inner.bottom()),
        outer.with_max_x(inner.left()),
        outer.with_min_x(inner.right()),
    ] {
        mesh.add_colored_rect(strip, edge.color);
    }
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("main_window_edge"),
    ))
    .add(mesh);
}
fn theme(dark: bool) -> egui::Theme {
    if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    }
}
fn semibold(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("Semibold".into()))
}
fn symbolic(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("Fluent".into()))
}

fn install_fonts(ctx: &egui::Context) {
    use egui::FontFamily as Family;
    let mut fonts = egui::FontDefinitions::default();
    let base = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:/Windows"))
        .join("Fonts");
    let mut load = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .filter_map(|&file| {
                let data = fs::read(base.join(file)).ok()?;
                fonts
                    .font_data
                    .insert(file.into(), egui::FontData::from_owned(data).into());
                Some(file.to_string())
            })
            .collect()
    };
    let mut regular = load(&["msyh.ttc"]);
    let mut bold = load(&["msyhbd.ttc"]);
    let mut symbols = load(&["SegoeIcons.ttf", "segmdl2.ttf"]);
    regular.extend(fonts.families[&Family::Proportional].iter().cloned());
    bold.extend(regular.iter().cloned());
    if symbols.is_empty() {
        symbols = regular.clone();
    }
    fonts.families.insert(Family::Monospace, regular.clone());
    fonts.families.insert(Family::Proportional, regular);
    fonts.families.insert(Family::Name("Semibold".into()), bold);
    fonts
        .families
        .insert(Family::Name("Fluent".into()), symbols);
    ctx.set_fonts(fonts);
}

fn design_style(ctx: &egui::Context, colors: Palette) {
    use egui::{Rounding, TextStyle};
    let mut st = egui::Style::default();
    st.visuals = if colors.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    st.text_styles = [
        (TextStyle::Heading, semibold(20.)),
        (TextStyle::Body, FontId::proportional(14.)),
        (TextStyle::Button, FontId::proportional(13.5)),
        (TextStyle::Small, FontId::proportional(12.)),
        (TextStyle::Monospace, FontId::monospace(13.)),
    ]
    .into();
    st.animation_time = 0.14;
    st.spacing.item_spacing = Vec2::new(12., 13.);
    st.spacing.button_padding = Vec2::new(13., 6.);
    st.spacing.interact_size = Vec2::new(34., 34.);
    st.spacing.icon_width = 16.;
    st.spacing.icon_width_inner = 10.;
    st.spacing.icon_spacing = 9.;
    st.spacing.slider_width = 112.;
    st.spacing.menu_margin = egui::Margin::same(7.);
    let v = &mut st.visuals;
    v.panel_fill = colors.bg;
    v.window_fill = colors.card;
    v.extreme_bg_color = colors.field;
    v.faint_bg_color = colors.field;
    v.code_bg_color = colors.hover;
    v.hyperlink_color = colors.accent;
    v.warn_fg_color = colors.alert;
    v.error_fg_color = colors.danger;
    v.selection.bg_fill = colors.selected;
    v.selection.stroke = Stroke::new(1.5_f32, colors.accent);
    v.window_rounding = Rounding::same(13.);
    v.menu_rounding = Rounding::same(9.);
    v.window_stroke = Stroke::NONE;
    v.window_shadow = egui::epaint::Shadow {
        offset: Vec2::new(0., 10.),
        blur: 32.,
        spread: 0.,
        color: Color32::from_black_alpha(if colors.dark { 96 } else { 43 }),
    };
    v.popup_shadow = egui::epaint::Shadow {
        offset: Vec2::new(0., 4.),
        blur: 14.,
        spread: 0.,
        color: Color32::from_black_alpha(if colors.dark { 80 } else { 36 }),
    };
    let widgets = &mut v.widgets;
    for (vis, fill, stroke, fg) in [
        (
            &mut widgets.noninteractive,
            colors.card,
            colors.line,
            colors.text,
        ),
        (
            &mut widgets.inactive,
            colors.card,
            colors.border,
            colors.text,
        ),
        (
            &mut widgets.hovered,
            colors.hover,
            colors.control,
            colors.text,
        ),
        (
            &mut widgets.active,
            colors.selected,
            colors.accent,
            colors.accent,
        ),
        (
            &mut widgets.open,
            colors.selected,
            colors.accent,
            colors.accent,
        ),
    ] {
        vis.expansion = 0.;
        vis.rounding = Rounding::same(6.);
        vis.bg_fill = fill;
        vis.weak_bg_fill = fill;
        vis.bg_stroke = Stroke::new(1_f32, stroke);
        vis.fg_stroke = Stroke::new(1.5_f32, fg);
    }
    widgets.inactive.bg_fill = colors.field;
    ctx.set_style_of(theme(colors.dark), st);
}

// Use the same spacing when measuring, truncating and painting labels.
fn tracking(text: &str) -> f32 {
    if text.chars().any(|ch| ch >= '\u{3000}') {
        0.85
    } else {
        0.4
    }
}
fn ui_copy(text: impl Into<String>) -> RichText {
    let text = text.into();
    let spacing = tracking(&text);
    RichText::new(text).extra_letter_spacing(spacing)
}
fn label_layout(p: &egui::Painter, text: &str, font: FontId, color: Color32) -> Arc<egui::Galley> {
    if font.family == egui::FontFamily::Monospace
        || matches!(&font.family,egui::FontFamily::Name(name) if name.as_ref()=="Fluent")
    {
        return p.layout_no_wrap(text.to_owned(), font, color);
    }
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.sections[0].format.extra_letter_spacing = tracking(text);
    p.layout_job(job)
}
// Align visible glyph bounds instead of mixing the different ascenders of Chinese,
// Latin and Windows icon fonts. All commands in a row receive the very same center y.
fn paint_label(
    p: &egui::Painter,
    anchor: egui::Pos2,
    align: Align2,
    text: &str,
    font: FontId,
    color: Color32,
) {
    if text.is_empty() {
        return;
    }
    let galley = label_layout(p, text, font, color);
    let bounds = if galley.mesh_bounds.is_positive() {
        galley.mesh_bounds
    } else {
        galley.rect
    };
    let pos = anchor - (align.pos_in_rect(&bounds) - egui::Pos2::ZERO);
    p.galley(pos, galley, color);
}
fn label_mid(p: &egui::Painter, at: egui::Pos2, text: &str, size: f32, color: Color32) {
    paint_label(
        p,
        at,
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(size),
        color,
    );
}
fn title_mid(p: &egui::Painter, at: egui::Pos2, text: &str, size: f32, color: Color32) {
    paint_label(p, at, Align2::LEFT_CENTER, text, semibold(size), color);
}
fn text_width(p: &egui::Painter, text: &str, font: FontId) -> f32 {
    label_layout(p, text, font, WHITE).size().x
}
fn fit_text(p: &egui::Painter, text: &str, font: FontId, width: f32) -> String {
    if width < 10. {
        return String::new();
    }
    if text_width(p, text, font.clone()) <= width {
        return text.to_owned();
    }
    let chars: Vec<_> = text.chars().collect();
    let (mut a, mut b) = (0, chars.len());
    while a < b {
        let n = (a + b).div_ceil(2);
        let mut s: String = chars[..n].iter().collect();
        s.push('…');
        if text_width(p, &s, font.clone()) <= width {
            a = n;
        } else {
            b = n - 1;
        }
    }
    format!("{}…", chars[..a].iter().collect::<String>())
}
fn hit(
    ui: &mut egui::Ui,
    r: egui::Rect,
    id: egui::Id,
    label: &str,
    enabled: bool,
) -> egui::Response {
    let res = ui.interact(
        r,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    res.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled && ui.is_enabled(), label)
    });
    if enabled {
        res.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        res
    }
}
fn outline(ui: &egui::Ui, r: egui::Rect, res: &egui::Response) {
    if res.has_focus() && ui.ctx().input(|i| !i.pointer.any_down()) {
        ui.painter()
            .rect_stroke(r.expand(1.), 7., Stroke::new(1.8_f32, surface(ui).accent));
    }
}
fn surface_rect(p: &egui::Painter, r: egui::Rect, pal: Palette) {
    p.rect(r, 12., pal.card, Stroke::new(1_f32, pal.border));
}
fn rule(p: &egui::Painter, r: egui::Rect, x: f32, h: f32, color: Color32) {
    p.vline(
        x,
        r.center().y - h / 2. ..=r.center().y + h / 2.,
        Stroke::new(1_f32, color),
    );
}
fn mode_slots(row: egui::Rect, left: f32, space: f32) -> [egui::Rect; 4] {
    // “仅音频” needs one more CJK character than the other labels.
    let extra = if space >= 254. { 14. } else { 0. };
    let width = ((space - extra - 3. * 4.) / 4.).min(92.);
    std::array::from_fn(|i| {
        let x = left + (width + 4.) * i as f32;
        middle(row, x, if i == 3 { width + extra } else { width }, 40.)
    })
}

fn middle(r: egui::Rect, x: f32, w: f32, h: f32) -> egui::Rect {
    egui::Rect::from_center_size(egui::pos2(x + w / 2., r.center().y), Vec2::new(w, h))
}

fn logo_pixels(edge: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((edge * edge * 4) as usize);
    let side = edge as f32;
    let curve = |x: f32, y: f32, s: f32, r: f32| {
        let a = x.abs() - s + r;
        let b = y.abs() - s + r;
        a.max(0.).hypot(b.max(0.)) + a.max(b).min(0.) - r
    };
    for j in 0..edge {
        for i in 0..edge {
            let x = (i as f32 + 0.5) / side - 0.5;
            let y = (j as f32 + 0.5) / side - 0.5;
            let alpha = (0.5 - curve(x, y, 0.49, 0.24) * side).clamp(0., 1.);
            let t = (0.45 + y * 0.84 + x * 0.48).clamp(0., 1.);
            let mut rgb = [12. + 17. * t, 151. - 88. * t, 255. - 36. * t];
            let corner =
                (curve(x, y, 0.273, 0.106).abs() - 0.037).max(0.064 - x.abs().min(y.abs()));
            let center = x.hypot(y) - 0.131;
            let white = (0.5 - side * corner.min(center)).clamp(0., 1.);
            for channel in &mut rgb {
                *channel += (255. - *channel) * white;
                pixels.push(*channel as u8);
            }
            pixels.push((alpha * 255.).round() as u8);
        }
    }
    pixels
}

// Local artwork for audio mode and for when the user has disabled live preview.
fn screen_art(ctx: &egui::Context) -> egui::TextureHandle {
    let (w, h) = (640usize, 400usize);
    let mut picture = egui::ColorImage::new([w, h], Color32::TRANSPARENT);
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| -> [f32; 3] {
        let f = t.clamp(0., 1.);
        std::array::from_fn(|i| a[i] + f * (b[i] - a[i]))
    };
    for x in 0..w {
        let u = x as f32 / (w - 1) as f32;
        let mut sheets = vec![];
        for layer in 0..8 {
            let k = layer as f32;
            let crest = 0.53 + 0.055 * k + (u * 5.1 + 0.64 + k * 0.25).sin() * (0.23 - 0.004 * k)
                - 0.27 * u;
            sheets.push(crest);
        }
        for y in 0..h {
            let v = y as f32 / (h - 1) as f32;
            let mut shade = mix(
                [36., 120., 244.],
                [77., 221., 247.],
                0.4 + 0.64 * u - 0.60 * v,
            );
            let sun = ((u - 0.73) * 1.42).hypot(v - 0.13);
            shade = mix(shade, [221., 247., 255.], (1. - sun * 1.8).max(0.).powi(2));
            for (n, &edge) in sheets.iter().enumerate() {
                let distance = v - edge;
                if distance < 0. {
                    continue;
                }
                let k = n as f32;
                let a = (0.5 + 0.5 * (u * 5.3 + k * 0.81).cos()).powi(2);
                let lit = mix([35., 110., 251.], [71., 227., 255.], a);
                let deep = mix([16., 45., 163.], [30., 135., 238.], a);
                let mut layer = mix(lit, deep, 1. - (-distance * 13.).exp());
                let light = 0.15 + 0.8 * (0.5 + 0.5 * (u * 4.2 + k * 0.64).sin());
                layer = mix(
                    layer,
                    [211., 255., 255.],
                    light * 0.84 * (-distance * 46.).exp(),
                );
                layer = mix(layer, [28., 27., 134.], (0.1 + 0.055 * k) * (1. - a));
                if n == 7 {
                    let curl = (0.90 - u * 0.70 + (u * 5. - 0.85).sin() * 0.14 - v).abs();
                    layer = mix(layer, [51., 172., 255.], (-curl * 8.).exp() * 0.65);
                }
                shade = mix(shade, layer, (distance * 400.).clamp(0., 1.));
            }
            let line = v - 0.88 + u * 0.12 - 0.18 * (u * 5.7 - 2.1).cos();
            if line >= 0. {
                let front = mix(
                    [11., 41., 154.],
                    [31., 144., 249.],
                    (u * 3.8).sin() * 0.5 + 0.48,
                );
                shade = mix(front, [105., 222., 255.], (-line * 18.).exp() * 0.64);
            }
            picture.pixels[y * w + x] =
                Color32::from_rgb(shade[0] as u8, shade[1] as u8, shade[2] as u8);
        }
    }
    ctx.load_texture("studio-screen", picture, egui::TextureOptions::LINEAR)
}

fn draw_monitor(
    ui: &egui::Ui,
    area: egui::Rect,
    art: &egui::TextureHandle,
    s: &Settings,
) -> egui::Rect {
    let p = ui.painter().with_clip_rect(area);
    let pal = surface(ui);
    let h = area.height().min(128.);
    let w = (h * 1.42).min(area.width() - 6.);
    let screen = egui::Rect::from_center_size(
        area.center() - Vec2::new(0., h * 0.07),
        Vec2::new(w, h * 0.81),
    );
    let base = screen.center_bottom();
    let metal = if pal.dark {
        rgb(0x728098)
    } else {
        rgb(0x9bb3cd)
    };
    let shine = if pal.dark {
        rgb(0xb1c2d8)
    } else {
        rgb(0xeaf3fc)
    };
    let center = base + Vec2::new(0., h * 0.137);
    for i in (1..=6).rev() {
        let m = i as f32;
        p.add(egui::Shape::ellipse_filled(
            center + Vec2::new(1., 3.),
            Vec2::new(w * 0.175 + m * 3., m * 0.86),
            Color32::from_black_alpha(7),
        ));
    }
    let neck = egui::Rect::from_center_size(
        base + Vec2::new(0., h * 0.070),
        Vec2::new(w * 0.167, h * 0.156),
    );
    let mut gradient = egui::Mesh::default();
    for (v, c) in [
        (neck.left_top(), rgb(0x647e9c)),
        (neck.right_top(), metal),
        (neck.right_bottom(), shine),
        (neck.left_bottom(), metal),
    ] {
        gradient.colored_vertex(v, c);
    }
    gradient.add_triangle(0, 1, 2);
    gradient.add_triangle(2, 3, 0);
    p.add(gradient);
    let foot = egui::Rect::from_center_size(center, Vec2::new(w * 0.36, 4.));
    p.rect_filled(foot, 2., metal);
    p.rect_filled(
        foot.shrink2(Vec2::new(1., 0.9))
            .translate(Vec2::new(0., -0.5)),
        2.,
        shine,
    );
    let shadow = egui::epaint::Shadow {
        offset: Vec2::new(0., 5.),
        blur: 14.,
        spread: 0.,
        color: Color32::from_rgba_unmultiplied(6, 45, 110, 48),
    };
    p.add(shadow.as_shape(screen, egui::Rounding::same(9.)));
    p.rect(screen, 8., rgb(0x15243e), Stroke::new(1.2_f32, metal));
    let inner = screen.shrink(4.);
    if s.mode == 4 || !s.live_preview {
        egui::Image::from_texture(art)
            .rounding(4.)
            .paint_at(ui, inner);
    }
    if s.mode == 4 {
        p.rect_filled(inner, 4., Color32::from_black_alpha(70));
        for i in 0..29 {
            let t = i as f32;
            let gain = (1. - (t - 14.).abs() / 17.) * (0.33 + (t * 1.92).cos().abs() * 0.67);
            p.rect_filled(
                egui::Rect::from_center_size(
                    inner.center() + Vec2::new((t - 14.) * w / 37., 0.),
                    Vec2::new(w / 64., inner.height() * 0.60 * gain),
                ),
                1.5,
                WHITE,
            );
        }
    }
    inner
}

fn vector_icon(ui: &egui::Ui, r: egui::Rect, kind: usize, c: Color32) {
    let p = ui.painter();
    let o = r.center() - Vec2::splat(9.);
    let pt = |x: f32, y: f32| o + Vec2::new(x, y);
    let line = |a: (f32, f32), b: (f32, f32)| {
        p.line_segment([pt(a.0, a.1), pt(b.0, b.1)], Stroke::new(1.5_f32, c));
    };
    match kind {
        0 | 3 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(1., 2.), Vec2::new(16., 11.)),
                2.,
                Stroke::new(1.5_f32, c),
            );
            line((9., 13.), (9., 17.));
            line((5., 17.), (13., 17.));
        }
        1 => {
            for (y, x) in [(4., 6.), (9., 12.), (14., 7.)] {
                line((1., y), (17., y));
                p.circle_filled(pt(x, y), 2.5, c);
            }
        }
        2 => {
            for (x, h) in [(2., 6.), (8., 13.), (14., 10.)] {
                p.rect_filled(
                    egui::Rect::from_min_size(pt(x, 17. - h), Vec2::new(3., h)),
                    1.,
                    c,
                );
            }
        }
        4 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(1., 2.), Vec2::splat(16.)),
                2.,
                Stroke::new(1.5_f32, c),
            );
            line((2., 15.), (7., 9.));
            line((7., 9.), (11., 13.));
            line((11., 13.), (15., 8.));
            p.circle_filled(pt(6., 6.), 1.5, c);
        }
        5 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(6., 1.), Vec2::new(6., 10.)),
                3.,
                Stroke::new(1.5_f32, c),
            );
            line((3., 9.), (3., 11.));
            line((3., 11.), (6., 14.));
            line((6., 14.), (12., 14.));
            line((12., 14.), (15., 11.));
            line((15., 11.), (15., 9.));
            line((9., 14.), (9., 18.));
        }
        6 => {
            p.circle_stroke(pt(9., 9.), 8., Stroke::new(1.5_f32, c));
            line((9., 8.), (9., 14.));
            p.circle_filled(pt(9., 4.5), 1., c);
        }
        7 => {
            let pts = vec![
                pt(1., 4.),
                pt(7., 4.),
                pt(9., 6.),
                pt(17., 6.),
                pt(17., 16.),
                pt(1., 16.),
            ];
            p.add(egui::Shape::closed_line(pts, Stroke::new(1.5_f32, c)));
        }
        8 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(1., 5.), Vec2::new(16., 11.)),
                2.,
                Stroke::new(1.5_f32, c),
            );
            p.circle_stroke(pt(9., 10.5), 3., Stroke::new(1.5_f32, c));
            line((5., 3.), (12., 3.));
        }
        9 => {
            line((6., 2.), (6., 16.));
            line((12., 2.), (12., 16.));
        }
        10 => {
            line((4., 4.), (14., 14.));
            line((14., 4.), (4., 14.));
        }
        11 => line((3., 10.), (15., 10.)),
        12 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(3., 3.), Vec2::splat(12.)),
                1.,
                Stroke::new(1.5_f32, c),
            );
        }
        13 => {
            line((2., 2.), (2., 14.));
            line((2., 2.), (13., 10.));
            line((2., 14.), (6., 11.));
            line((6., 11.), (10., 17.));
        }
        14 => {
            line((1., 6.), (1., 1.));
            line((1., 1.), (6., 1.));
            line((12., 1.), (17., 1.));
            line((17., 1.), (17., 6.));
            line((1., 12.), (1., 17.));
            line((1., 17.), (6., 17.));
            line((12., 17.), (17., 17.));
            line((17., 17.), (17., 12.));
        }
        16 => {
            line((5., 2.), (15., 9.));
            line((15., 9.), (5., 16.));
            line((5., 16.), (5., 2.));
        }
        17 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(1., 4.), Vec2::new(11., 10.)),
                2.,
                Stroke::new(1.5_f32, c),
            );
            line((12., 7.), (17., 4.));
            line((17., 4.), (17., 14.));
            line((17., 14.), (12., 11.));
        }
        18 => {
            line((3., 3.), (15., 3.));
            line((9., 3.), (9., 16.));
            line((6., 16.), (12., 16.));
        }
        19 => {
            p.circle_stroke(pt(9., 9.), 7.5, Stroke::new(1.5_f32, c));
            line((9., 4.), (9., 9.));
            line((9., 9.), (13., 10.));
        }
        21 => {
            line((9., 2.), (9., 11.));
            line((5., 7.), (9., 11.));
            line((13., 7.), (9., 11.));
            line((2., 13.), (2., 16.));
            line((2., 16.), (16., 16.));
            line((16., 16.), (16., 13.));
        }
        20 => {
            line((3., 12.), (9., 6.));
            line((9., 6.), (15., 12.));
        }
        22 => {
            p.rect_stroke(
                egui::Rect::from_min_size(pt(1., 2.), Vec2::new(15., 11.)),
                2.,
                Stroke::new(1.4_f32, c),
            );
            p.rect_filled(
                egui::Rect::from_min_size(pt(10., 10.), Vec2::new(8., 7.)),
                2.,
                c,
            );
            p.circle_stroke(pt(14., 10.), 2.6, Stroke::new(1.4_f32, c));
        }
        23 => {
            line((3., 9.), (7., 13.));
            line((7., 13.), (15., 5.));
        }
        24 => {
            for y in [4., 9., 14.] {
                line((2., y), (16., y));
            }
        }
        25 => {
            line((7., 2.), (16., 11.));
            line((9., 4.), (5., 9.));
            line((14., 9.), (9., 13.));
            line((3., 7.), (11., 15.));
            line((7., 11.), (2., 16.));
        }
        26 => {
            line((3., 3.), (15., 3.));
            line((5., 3.), (5., 11.));
            line((13., 3.), (13., 11.));
            line((2., 11.), (16., 11.));
            line((9., 11.), (9., 17.));
        }
        27 => {
            for i in 0..3 {
                for j in 0..3 {
                    p.rect_filled(
                        egui::Rect::from_min_size(
                            pt(1. + i as f32 * 5.8, 1. + j as f32 * 5.8),
                            Vec2::splat(4.8),
                        ),
                        0.6,
                        if (i + j) % 2 == 0 {
                            c
                        } else {
                            c.gamma_multiply(0.42)
                        },
                    );
                }
            }
        }
        28 => {
            line((2., 12.), (13., 1.));
            line((2., 12.), (1., 17.));
            line((1., 17.), (6., 16.));
            line((6., 16.), (17., 5.));
            line((13., 1.), (17., 5.));
            line((10., 4.), (14., 8.));
        }
        29 => {
            p.rect_filled(
                egui::Rect::from_center_size(r.center(), Vec2::splat(12.)),
                1.5,
                c,
            );
        }
        30 => {
            p.circle_filled(r.center(), 6., c);
        }
        _ => {
            line((2., 9.), (6., 9.));
            line((6., 9.), (12., 3.));
            line((12., 3.), (12., 16.));
            line((12., 16.), (6., 11.));
            line((6., 11.), (2., 11.));
        }
    }
}

// Segoe Fluent Icons on Windows 11, MDL2 on Windows 10. Keep the in-app
// vector set as a fallback when neither font is installed.
fn glyph(ui: &egui::Ui, r: egui::Rect, kind: usize, size: f32, color: Color32) {
    if kind == 22 {
        let center = r.center();
        let w = size * 0.80;
        let fg = egui::Rect::from_center_size(
            center + Vec2::new(-w * 0.125, w * 0.115),
            Vec2::new(w, w * 0.76),
        );
        let stroke = Stroke::new(1.35_f32, color);
        ui.painter().rect_stroke(fg, 2., stroke);
        ui.painter().add(egui::Shape::line(
            vec![
                fg.left_top() + Vec2::new(3., -3.),
                fg.right_top() + Vec2::new(1., -3.),
                fg.right_top() + Vec2::new(3., -1.),
                fg.right_bottom() + Vec2::new(3., -3.),
            ],
            stroke,
        ));
        return;
    }
    if matches!(kind, 13 | 14 | 27) {
        vector_icon(ui, r, kind, color);
        return;
    }
    let code = match kind {
        0 => 0xe7f4,
        1 => 0xe9e9,
        2 => 0xe9e9,
        3 => 0xe80f,
        4 => 0xe91b,
        5 => 0xe720,
        6 => 0xe946,
        7 => 0xe8b7,
        8 => 0xe722,
        9 => 0xe769,
        10 => 0xe8bb,
        11 => 0xe921,
        12 => 0xe922,
        13 => 0xe7c9,
        14 => 0xe8fe,
        15 => 0xe767,
        16 => 0xe768,
        17 => 0xe714,
        18 => 0xe8d2,
        19 => 0xe917,
        20 => 0xe70e,
        21 => 0xe896,
        22 => 0xe78b,
        23 => 0xe73e,
        24 => 0xe700,
        25 => 0xe718,
        26 => 0xe842,
        27 => 0xe71d,
        28 => 0xe70f,
        31 => 0xe713,
        32 => 0xe70d,
        33 => 0xe923,
        34 => 0xe765,
        35 => 0xe708,
        36 => 0xe706,
        37 => 0xe74f,
        38 => 0xec54,
        39 => 0xe76c,
        40 => 0xe838,
        41 => 0xe8b8,
        42 => 0xe7ba,
        43 => 0xe916,
        44 => 0xe8f1,
        45 => 0xe7c8,
        46 => 0xe8aa,
        47 => 0xe73f,
        48 => 0xe72c,
        49 => 0xe770,
        50 => 0xe8fe,
        51 => 0xe7f6,
        52 => 0xe8f4,
        53 => 0xe8d4,
        54 => 0xe71a,
        55 => 0xe7a8,
        56 => 0xe740,
        57 => 0xe8b9,
        58 => 0xe91b,
        59 => 0xe90b,
        74 => 0xe74e,
        _ => 0,
    };
    let font = symbolic(size);
    let ch = char::from_u32(code).unwrap_or_default();
    if code != 0 && ui.fonts(|f| f.has_glyph(&font, ch)) {
        paint_label(
            ui.painter(),
            r.center(),
            Align2::CENTER_CENTER,
            &ch.to_string(),
            font,
            color,
        );
    } else {
        vector_icon(
            ui,
            r,
            match kind {
                31 => 1,
                32 | 39 => 20,
                33 => 12,
                37 => 15,
                38 => 5,
                40 => 7,
                41 => 17,
                43 => 19,
                47 => 12,
                _ => kind,
            },
            color,
        );
    }
}
fn icon(ui: &egui::Ui, r: egui::Rect, kind: usize, color: Color32) {
    glyph(
        ui,
        r,
        kind,
        if matches!(kind, 10..=12 | 20 | 32 | 33 | 39) {
            13.
        } else {
            17.
        },
        color,
    )
}
trait ToolHint {
    fn tool_hint(self, text: impl Into<egui::WidgetText>) -> Self;
}
impl ToolHint for egui::Response {
    fn tool_hint(self, text: impl Into<egui::WidgetText>) -> Self {
        // Leave room for the hand cursor without enlarging the button's hit area.
        let r = self.rect;
        let anchor = r.with_max_y(r.bottom() + 24.).with_max_x(r.right() + 20.);
        self.with_new_rect(anchor)
            .on_hover_text(text)
            .with_new_rect(r)
    }
}

fn icon_button(ui: &mut egui::Ui, r: egui::Rect, id: &str, kind: usize, tip: &str) -> bool {
    let pal = surface(ui);
    let res = hit(ui, r, egui::Id::new(id), tip, true).tool_hint(tip);
    if res.hovered() || res.is_pointer_button_down_on() {
        ui.painter().rect_filled(
            r,
            6.,
            if res.is_pointer_button_down_on() {
                pal.selected
            } else {
                pal.hover
            },
        );
    }
    icon(
        ui,
        r,
        kind,
        if res.hovered() { pal.accent } else { pal.text },
    );
    outline(ui, r, &res);
    res.clicked()
}
fn switch(ui: &mut egui::Ui, r: egui::Rect, id: &str, label: &str, on: &mut bool, enabled: bool) {
    let pal = surface(ui);
    let res = ui.interact(
        r.expand2(Vec2::new(3., 5.)),
        egui::Id::new(id),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if enabled && res.clicked() {
        *on = !*on;
    }
    res.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            enabled && ui.is_enabled(),
            *on,
            label,
        )
    });
    if res.hovered() && enabled {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let progress = ui
        .ctx()
        .animate_bool_with_time(res.id.with("on"), *on, 0.13);
    let mut active = if pal.dark {
        rgb(0x77b7ff)
    } else {
        rgb(0x0866ce)
    };
    if !enabled {
        active = pal.control;
    }
    let track = if *on {
        active
    } else if res.hovered() {
        pal.hover
    } else {
        pal.field
    };
    let outline_color = if *on { active } else { pal.control };
    let ball_color = if !enabled {
        pal.muted
    } else if *on {
        if pal.dark {
            rgb(0x10233c)
        } else {
            WHITE
        }
    } else {
        pal.muted
    };
    ui.painter()
        .rect(r, r.height() / 2., track, Stroke::new(1_f32, outline_color));
    let x = r.left() + r.height() / 2. + (r.width() - r.height()) * progress;
    ui.painter().circle_filled(
        egui::pos2(x, r.center().y),
        if res.hovered() { 6.8 } else { 6.1 },
        ball_color,
    );
    outline(ui, r.expand(1.), &res);
}
fn action_button(
    ui: &mut egui::Ui,
    r: egui::Rect,
    id: &str,
    label: &str,
    kind: Option<usize>,
    enabled: bool,
) -> bool {
    let pal = surface(ui);
    let response = hit(ui, r, egui::Id::new(id), label, enabled);
    let hovered = enabled && response.hovered();
    let (bg, stroke, color) = if !enabled {
        (pal.field, pal.line, pal.control)
    } else if response.is_pointer_button_down_on() {
        (pal.selected, pal.accent, pal.accent)
    } else if hovered {
        (pal.hover, pal.control, pal.text)
    } else {
        (pal.card, pal.border, pal.text)
    };
    ui.painter().rect(r, 7., bg, Stroke::new(1_f32, stroke));
    let width = text_width(ui.painter(), label, FontId::proportional(13.5));
    let extra = if kind.is_some() { 23. } else { 0. };
    let x = r.center().x - (width + extra) / 2.;
    if let Some(i) = kind {
        glyph(ui, middle(r, x, 16., 16.), i, 15., color);
    }
    label_mid(
        ui.painter(),
        egui::pos2(x + extra, r.center().y),
        label,
        13.5,
        color,
    );
    outline(ui, r, &response);
    enabled && response.clicked()
}
fn accent_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let pal = surface(ui);
    ui.add(
        egui::Button::new(ui_copy(label).font(semibold(13.5)).color(if pal.dark {
            NIGHT.bg
        } else {
            WHITE
        }))
        .fill(pal.accent)
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(78., 33.)),
    )
}
fn tick(ui: &mut egui::Ui, value: &mut bool, label: &str) -> egui::Response {
    let pal = surface(ui);
    let font = FontId::proportional(13.5);
    let g = label_layout(ui.painter(), label, font, pal.text);
    let (r, mut res) = ui.allocate_exact_size(
        Vec2::new(
            g.size().x.ceil() + 27.,
            ui.spacing().interact_size.y.max(26.),
        ),
        Sense::click(),
    );
    if res.clicked() {
        *value = !*value;
        res.mark_changed();
    }
    res.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *value, label)
    });
    let box_r = middle(r, r.left(), 17., 17.);
    let stroke = if *value || res.hovered() {
        pal.accent
    } else {
        pal.control
    };
    ui.painter().rect(
        box_r,
        4.,
        if *value {
            pal.accent
        } else if res.hovered() {
            pal.hover
        } else {
            pal.card
        },
        Stroke::new(1_f32, stroke),
    );
    if *value {
        glyph(ui, box_r, 23, 11.5, if pal.dark { NIGHT.bg } else { WHITE });
    }
    label_mid(
        ui.painter(),
        r.left_center() + Vec2::new(25., 0.),
        label,
        13.5,
        pal.text,
    );
    outline(ui, r, &res);
    res.on_hover_cursor(egui::CursorIcon::PointingHand)
}
fn section(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    let pal = surface(ui);
    egui::Frame::none()
        .fill(pal.card)
        .stroke(Stroke::new(1_f32, pal.border))
        .rounding(12.)
        .inner_margin(egui::Margin::symmetric(16., 11.))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.;
            body(ui);
        });
}

fn choice(ui: &mut egui::Ui, id: &str, v: &mut usize, options: &[&str]) {
    egui::ComboBox::from_id_salt(id)
        .width(150.)
        .selected_text(ui_copy(options[*v]))
        .show_ui(ui, |ui| {
            for (i, item) in options.iter().enumerate() {
                ui.selectable_value(v, i, ui_copy(*item));
            }
        });
}
fn number(ui: &mut egui::Ui, id: &str, v: &mut u32, options: &[u32], unit: &str) {
    egui::ComboBox::from_id_salt(id)
        .width(150.)
        .selected_text(ui_copy(format!("{v} {unit}")))
        .show_ui(ui, |ui| {
            for &item in options {
                ui.selectable_value(v, item, ui_copy(format!("{item} {unit}")));
            }
        });
}
fn position(ui: &mut egui::Ui, position: &mut usize) {
    let (grid, _) = ui.allocate_exact_size(Vec2::new(102., 66.), Sense::hover());
    let pal = surface(ui);
    for i in 0..9 {
        let rect = egui::Rect::from_min_size(
            grid.min + Vec2::new(35. * (i % 3) as f32, 23. * (i / 3) as f32),
            Vec2::new(32., 20.),
        );
        let label = [
            "左上", "上方", "右上", "左侧", "居中", "右侧", "左下", "下方", "右下",
        ][i];
        let res = hit(ui, rect, ui.id().with(("mark", i)), label, true).on_hover_text(label);
        if res.clicked() {
            *position = i;
        }
        ui.painter().rect_filled(
            rect,
            4.,
            if *position == i {
                pal.accent
            } else if res.hovered() {
                pal.control
            } else {
                pal.border
            },
        );
        if *position == i {
            glyph(ui, rect, 23, 12., if pal.dark { NIGHT.bg } else { WHITE });
        }
        outline(ui, rect, &res);
    }
}

fn note(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    ui.label(
        ui_copy(text)
            .color(surface(ui).muted)
            .size(13.)
            .line_height(Some(21.)),
    )
}
fn level_control(
    ui: &mut egui::Ui,
    value: &mut u32,
    min: u32,
    max: u32,
    suffix: &str,
    enabled: bool,
) -> bool {
    let pal = surface(ui);
    let mut changed = false;
    ui.scope(|ui| {
        if !enabled {
            ui.disable();
        }
        let style = ui.style_mut();
        style.spacing.interact_size.y = 21.;
        style.spacing.slider_rail_height = 4.;
        style.visuals.slider_trailing_fill = true;
        style.visuals.selection.bg_fill = pal.accent;
        style.visuals.widgets.inactive.bg_fill = pal.border;
        style.visuals.widgets.inactive.fg_stroke = Stroke::new(2.4_f32, pal.accent);
        style.visuals.widgets.hovered.bg_fill = pal.accent;
        style.visuals.widgets.hovered.fg_stroke = Stroke::new(2.5_f32, pal.card);
        style.visuals.widgets.active.bg_fill = pal.accent;
        style.visuals.widgets.active.fg_stroke = Stroke::new(2.5_f32, pal.card);
        changed = ui
            .add(egui::Slider::new(value, min..=max).show_value(false))
            .changed();
    });
    let typed = ui
        .add_enabled(
            enabled,
            egui::DragValue::new(value).range(min..=max).suffix(suffix),
        )
        .changed();
    changed || typed
}
fn form_row(ui: &mut egui::Ui) -> egui::Rect {
    ui.allocate_exact_size(Vec2::new(ui.available_width(), 35.), Sense::hover())
        .0
}
fn field(ui: &mut egui::Ui, row: egui::Rect, id: &str, body: impl FnOnce(&mut egui::Ui)) {
    let mut input = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(row)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    input.spacing_mut().item_spacing.x = 11.;
    input.spacing_mut().button_padding = Vec2::new(10., 5.);
    body(&mut input);
}
fn form(ui: &mut egui::Ui, label: &str, body: impl FnOnce(&mut egui::Ui)) {
    let r = form_row(ui);
    let width = if r.width() >= 480. { 116. } else { 96. };
    label_mid(ui.painter(), r.left_center(), label, 13.5, surface(ui).text);
    field(
        ui,
        egui::Rect::from_min_max(r.min + Vec2::new(width, 0.), r.max),
        label,
        body,
    );
}
fn setting_line(
    ui: &mut egui::Ui,
    label: &str,
    button: &str,
    body: impl FnOnce(&mut egui::Ui),
) -> bool {
    let r = form_row(ui);
    let pale = surface(ui);
    let section = if r.width() > 520. { 116. } else { 94. };
    let stacked = r.width() < 475.;
    label_mid(ui.painter(), r.left_center(), label, 13.5, pale.text);
    let right = if stacked { r.right() } else { r.right() - 119. };
    field(
        ui,
        egui::Rect::from_min_max(
            r.min + Vec2::new(section, 0.),
            egui::pos2(right, r.bottom()),
        ),
        label,
        body,
    );
    let end = if stacked { form_row(ui) } else { r };
    action_button(
        ui,
        middle(end, end.right() - 105., 105., 32.),
        button,
        button,
        None,
        true,
    )
}
fn option_pair(ui: &mut egui::Ui, a: &mut bool, first: &str, b: &mut bool, second: &str) {
    let x = ui.next_widget_position().x;
    tick(ui, a, first);
    let gap = (x + 139. - ui.next_widget_position().x).max(0.);
    ui.add_space(gap);
    tick(ui, b, second);
}
fn hotkey_row(ui: &mut egui::Ui, s: &mut Settings, i: usize) {
    let prev = s.keys[i];
    let k = &mut s.keys[i];
    let r = form_row(ui);
    let compact = r.width() < 560.;
    let row_width = 136.;
    field(
        ui,
        middle(r, r.left(), row_width, 34.),
        &format!("hotkey_label_{i}"),
        |ui| {
            tick(ui, &mut k.enabled, KEY_NAMES[i]);
        },
    );
    let mut start = r.left() + row_width;
    for (n, (v, t)) in [
        (&mut k.ctrl, "Ctrl"),
        (&mut k.alt, "Alt"),
        (&mut k.shift, "Shift"),
    ]
    .into_iter()
    .enumerate()
    {
        let step = if compact { 63. } else { 76. };
        field(
            ui,
            middle(r, start, step, 34.),
            &format!("mod_{i}_{n}"),
            |ui| {
                if !k.enabled {
                    ui.disable();
                }
                tick(ui, v, t);
            },
        );
        start += step;
    }
    if r.width() < 440. {
        start = r.left();
    }
    let end = if r.width() < 440. { form_row(ui) } else { r };
    field(
        ui,
        middle(end, start, 84., 34.),
        &format!("key_select_{i}"),
        |ui| {
            if !k.enabled {
                ui.disable();
            }
            egui::ComboBox::from_id_salt(("hotkey", i))
                .width(76.)
                .selected_text(KEYS[k.number as usize - 1])
                .show_ui(ui, |ui| {
                    for (n, &name) in KEYS.iter().enumerate() {
                        ui.selectable_value(&mut k.number, n as u8 + 1, name);
                    }
                });
        },
    );
    if k.number > 12 && !k.ctrl && !k.alt {
        k.ctrl = true;
    }
    let reset = middle(
        end,
        end.right() - if compact { 36. } else { 105. },
        if compact { 36. } else { 105. },
        32.,
    );
    let reset = if compact {
        icon_button(ui, reset, &format!("reset_{i}"), 48, "重置热键")
    } else {
        action_button(
            ui,
            reset,
            &format!("reset_{i}"),
            "重置",
            Some(48),
            k.enabled,
        )
    };
    if reset {
        *k = key_defaults()[i];
    }
    if prev != s.keys[i] && s.keys[i].enabled {
        if let Some(j) = (0..6).find(|&j| j != i && s.keys[j] == s.keys[i]) {
            s.keys[j].enabled = false;
        }
    }
}
fn input_time(ui: &mut egui::Ui, value: &mut u32) {
    let (mut h, mut m, mut s) = (*value / 3600, *value / 60 % 60, *value % 60);
    ui.add(egui::DragValue::new(&mut h).range(0..=24).suffix(" 时"));
    ui.add(egui::DragValue::new(&mut m).range(0..=59).suffix(" 分"));
    ui.add(egui::DragValue::new(&mut s).range(0..=59).suffix(" 秒"));
    *value = (h * 3600 + m * 60 + s).min(86400);
}
fn recycle(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[repr(C)]
    struct Op {
        owner: isize,
        op: u32,
        src: *const u16,
        dest: *const u16,
        flags: u16,
        cancelled: i32,
        map: isize,
        title: *const u16,
    }
    #[link(name = "shell32")]
    extern "system" {
        fn SHFileOperationW(op: *mut Op) -> i32;
    }
    let from: Vec<_> = path.as_os_str().encode_wide().chain([0u16, 0]).collect();
    let mut op = Op {
        owner: 0,
        op: 3,
        src: from.as_ptr(),
        dest: std::ptr::null(),
        flags: 0x0040 | 0x0004 | 0x4000,
        cancelled: 0,
        map: 0,
        title: std::ptr::null(),
    };
    let result = unsafe { SHFileOperationW(&mut op) };
    if result == 0 && op.cancelled == 0 {
        Ok(())
    } else {
        Err(format!("删除已取消或失败（{result}）"))
    }
}

fn next_start(
    now: chrono::DateTime<chrono::Local>,
    time: [u32; 2],
) -> Result<chrono::DateTime<chrono::Local>, String> {
    let today = now
        .date_naive()
        .and_hms_opt(time[0], time[1], 0)
        .ok_or("请输入有效的本地时间")?;
    let date = if today <= now.naive_local() {
        today + chrono::Duration::days(1)
    } else {
        today
    };
    date.and_local_timezone(chrono::Local)
        .single()
        .ok_or("该时刻发生夏令时切换，请选择其他时间".into())
}

mod annotation {
    use super::*;
    pub enum Shape {
        Ink(Vec<egui::Pos2>, Color32),
        Mask(egui::Rect, egui::TextureHandle),
    }
    pub struct Canvas {
        pub screen: [i32; 4],
        pub active: bool,
        pub pen: bool,
        pub color: Color32,
        strokes: Vec<Shape>,
        path: Vec<egui::Pos2>,
        entering: bool,
    }
    impl Canvas {
        pub fn new(screen: [i32; 4], pen: bool) -> Self {
            Self {
                screen,
                active: true,
                pen,
                color: DAY.danger,
                strokes: vec![],
                path: vec![],
                entering: true,
            }
        }
        fn mosaic(&self, ctx: &egui::Context, r: egui::Rect, scale: f32) -> egui::TextureHandle {
            let [sx, sy, _, _] = self.screen;
            let w = (r.width() * scale).round().max(1.) as i32;
            let h = (r.height() * scale).round().max(1.) as i32;
            let x = sx + (r.left() * scale).round() as i32;
            let y = sy + ((r.top() + 35.) * scale).round() as i32;
            let tile = (scale * 13.).max(8.) as usize;
            let tw = (w as usize).div_ceil(tile);
            let th = (h as usize).div_ceil(tile);
            let mut mask = egui::ColorImage::new([tw, th], NIGHT.border);
            if let Ok(surface) = follow::Surface::new(w, h) {
                if let Ok(pixels) = surface.capture(x, y, false) {
                    for row in 0..th {
                        for col in 0..tw {
                            let mut sum = [0u32; 3];
                            let mut n = 0;
                            for j in (row * tile..((row + 1) * tile).min(h as usize)).step_by(3) {
                                for i in (col * tile..((col + 1) * tile).min(w as usize)).step_by(3)
                                {
                                    let offset = 4 * (j * w as usize + i);
                                    for k in 0..3 {
                                        sum[k] += pixels[offset + 2 - k] as u32;
                                    }
                                    n += 1;
                                }
                            }
                            let [rr, g, b] = sum.map(|v| (v / n) as u8);
                            mask.pixels[row * tw + col] = Color32::from_rgb(rr, g, b);
                        }
                    }
                }
            }
            ctx.load_texture("马赛克", mask, egui::TextureOptions::NEAREST)
        }
        pub fn show(&mut self, ctx: &egui::Context) -> bool {
            let mut area = self.screen;
            let scale = desktop::scale_at(area, ctx.pixels_per_point());
            let margin = (35. * scale).round() as i32;
            area[1] += margin;
            area[3] -= margin;
            let title = format!("Screen Studio · 屏幕标注 {}", std::process::id());
            let builder = picker::viewport(&title, area, scale)
                .with_mouse_passthrough(!self.active)
                .with_active(self.active);
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("annotation_layer"),
                builder,
                |c, _| {
                    let _ = picker::place(&title, area, false);
                    if self.entering {
                        c.send_viewport_cmd(egui::ViewportCommand::Focus);
                        self.entering = false;
                    }
                    let p = c.layer_painter(egui::LayerId::background());
                    let screen = c.screen_rect();
                    if self.active {
                        p.rect_filled(screen, 0., Color32::from_black_alpha(2));
                    }
                    for stroke in &self.strokes {
                        match stroke {
                            Shape::Ink(path, col) => {
                                p.add(egui::Shape::line(path.clone(), Stroke::new(3_f32, *col)));
                            }
                            Shape::Mask(rect, tex) => {
                                p.image(
                                    tex.id(),
                                    *rect,
                                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                                    Color32::WHITE,
                                );
                            }
                        }
                    }
                    if c.input(|i| i.viewport().close_requested()) {
                        self.active = false;
                        self.strokes.clear();
                    }
                    if !self.active {
                        return;
                    }
                    c.request_repaint_after(Duration::from_millis(16));
                    c.set_cursor_icon(egui::CursorIcon::Crosshair);
                    let dock = egui::Area::new(egui::Id::new("draw_controls"))
                        .anchor(Align2::CENTER_TOP, Vec2::new(0., 8.))
                        .show(c, |ui| {
                            egui::Frame::popup(ui.style())
                                .fill(surface(ui).panel)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.selectable_value(&mut self.pen, true, ui_copy("画笔"));
                                        ui.selectable_value(
                                            &mut self.pen,
                                            false,
                                            ui_copy("马赛克"),
                                        );
                                        for col in [
                                            surface(ui).danger,
                                            Color32::YELLOW,
                                            surface(ui).accent,
                                            Color32::LIGHT_GREEN,
                                        ] {
                                            let (r, res) = ui.allocate_exact_size(
                                                Vec2::splat(21.),
                                                Sense::click(),
                                            );
                                            ui.painter().circle_filled(r.center(), 8., col);
                                            if col == self.color {
                                                ui.painter().circle_stroke(
                                                    r.center(),
                                                    10.,
                                                    Stroke::new(1.3_f32, surface(ui).text),
                                                );
                                            }
                                            if res.clicked() {
                                                self.color = col;
                                                self.pen = true;
                                            }
                                        }
                                        if ui.button(ui_copy("撤销")).clicked() {
                                            self.strokes.pop();
                                        }
                                        if ui.button(ui_copy("清空")).clicked() {
                                            self.strokes.clear();
                                        }
                                        if ui.button(ui_copy("完成")).clicked() {
                                            self.active = false;
                                            self.path.clear();
                                        }
                                    })
                                });
                        })
                        .response
                        .rect
                        .expand(6.);
                    if c.input(|i| {
                        i.key_pressed(egui::Key::Escape) || i.pointer.secondary_clicked()
                    }) {
                        self.path.clear();
                        self.active = false;
                        return;
                    }
                    if c.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Z)) {
                        self.strokes.pop();
                    }
                    let Some(pos) = c.input(|i| i.pointer.latest_pos()) else {
                        return;
                    };
                    if c.input(|i| i.pointer.primary_pressed()) && !dock.contains(pos) {
                        self.path = vec![pos];
                    }
                    if self.path.is_empty() {
                        return;
                    }
                    if self.path.last().unwrap().distance(pos) > 1. {
                        self.path.push(pos);
                    }
                    let rect = egui::Rect::from_two_pos(self.path[0], pos).intersect(screen);
                    if self.pen {
                        p.add(egui::Shape::line(
                            self.path.clone(),
                            Stroke::new(3_f32, self.color),
                        ));
                    } else {
                        p.rect_stroke(rect, 2., Stroke::new(2_f32, NIGHT.accent));
                    }
                    if c.input(|i| i.pointer.primary_released()) {
                        let path = std::mem::take(&mut self.path);
                        if self.pen && path.len() > 1 {
                            self.strokes.push(Shape::Ink(path, self.color));
                        } else if !self.pen && rect.width() > 5. && rect.height() > 5. {
                            let tex = self.mosaic(c, rect, scale);
                            self.strokes.push(Shape::Mask(rect, tex));
                        }
                    }
                },
            );
            self.active || !self.strokes.is_empty()
        }
        pub fn select(&mut self, pen: bool) {
            self.active = !self.active || self.pen != pen;
            self.pen = pen;
            self.entering = self.active;
            self.path.clear();
        }
    }
}

// Keep the pointer grip and the window in desktop pixels for the whole drag.
// Otherwise winit resizes and repositions on each WM_DPICHANGED. At a shared
// edge that resize can put the window straight back on the previous monitor.
mod title_drag {
    use super::{desktop, egui, selection_ui, Vec2};
    use windows::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    };

    #[link(name = "user32")]
    extern "system" {
        fn GetDpiForWindow(h: HWND) -> u32;
        fn GetCapture() -> HWND;
    }

    type Point = [i32; 2];
    type Bounds = [i32; 4];

    unsafe extern "system" fn moving(
        h: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if msg == WM_DPICHANGED {
            return LRESULT(0);
        }
        DefSubclassProc(h, msg, wp, lp)
    }

    fn destination([x, y]: Point) -> Option<(Bounds, u32)> {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return None;
            }
        }
        let r = info.rcWork;
        let work = [r.left, r.top, r.right - r.left, r.bottom - r.top];
        Some((work, (96. * desktop::scale_at(work, 1.)).round() as u32))
    }

    fn landing(
        start: Bounds,
        grip: Point,
        cursor: Point,
        work: Bounds,
        from: u32,
        to: u32,
    ) -> Bounds {
        let scaled = |v: i32| (v as f64 * to as f64 / from as f64).round() as i32;
        let [x, y, w, h] = work;
        let width = scaled(start[2]);
        let height = scaled(start[3]);
        [
            (cursor[0] - scaled(grip[0])).clamp(x, x + (w - width).max(0)),
            (cursor[1] - scaled(grip[1])).clamp(y, y + (h - height).max(0)),
            width,
            height,
        ]
    }

    pub struct Drag {
        window: isize,
        start: Bounds,
        grip: Point,
        dpi: u32,
        last: Point,
    }

    impl Drag {
        fn hwnd(&self) -> HWND {
            HWND(self.window as *mut _)
        }

        pub fn begin(response: &egui::Response) -> Option<Self> {
            let ctx = &response.ctx;
            let raw = selection_ui::main_window()?;
            let hwnd = HWND(raw as *mut _);
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let screens = desktop::monitors();
            // Keep normal Windows snapping and maximize/restore for uniform DPI.
            if screens.len() < 2
                || !screens
                    .iter()
                    .any(|m| (desktop::scale_at(m.rect, 1.) * 96.).round() as u32 != dpi)
            {
                return None;
            }
            let press = ctx.input(|i| i.pointer.press_origin())?;
            let px = ctx.pixels_per_point();
            let mut grip = [(press.x * px).round() as i32, (press.y * px).round() as i32];
            if unsafe { IsZoomed(hwnd).as_bool() } {
                let old = selection_ui::rect(raw)?;
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let restored = selection_ui::rect(raw)?;
                grip[0] = (grip[0] as f64 * restored[2] as f64 / old[2] as f64).round() as i32;
            }
            Self::attach(raw, grip)
        }

        fn attach(window: isize, grip: Point) -> Option<Self> {
            let start = selection_ui::rect(window)?;
            let hwnd = HWND(window as *mut _);
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            if dpi == 0 || !unsafe { SetWindowSubclass(hwnd, Some(moving), 1, 0).as_bool() } {
                return None;
            }
            Some(Self {
                window,
                start,
                grip,
                dpi,
                last: [start[0], start[1]],
            })
        }

        fn move_to(&mut self, pos: Point) {
            if self.last == pos {
                return;
            }
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd(),
                    None,
                    pos[0],
                    pos[1],
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            self.last = pos;
        }

        fn follow(&mut self, [x, y]: Point) {
            self.move_to([x - self.grip[0], y - self.grip[1]]);
        }

        fn finish(&mut self, cursor: Point) {
            let hwnd = self.hwnd();
            let Some((work, target)) = destination(cursor) else {
                return;
            };
            // The cursor can cross the seam before the majority of the window.
            // Make the destination unambiguous before winit checks MonitorFromWindow.
            if unsafe { GetDpiForWindow(hwnd) } != target {
                let [x, y, ..] = landing(self.start, self.grip, cursor, work, self.dpi, self.dpi);
                self.move_to([x, y]);
            }
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            if dpi == self.dpi || dpi == 0 {
                return;
            }
            let [x, y, w, h] = landing(self.start, self.grip, cursor, work, self.dpi, dpi);
            let bounds = RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            };
            // Replay only the final scale change. The OS-owned suggested rect
            // was valid only during the original message, so use a fresh one.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(moving), 1);
                SendMessageW(
                    hwnd,
                    WM_DPICHANGED,
                    WPARAM((dpi | (dpi << 16)) as usize),
                    LPARAM(std::ptr::addr_of!(bounds) as isize),
                );
            }
            self.window = 0;
        }

        fn update(&mut self, ctx: &egui::Context) -> bool {
            let (cancel, pressed) =
                ctx.input(|i| (i.key_pressed(egui::Key::Escape), i.pointer.primary_down()));
            let cursor = desktop::mouse_pos();
            if cancel || cursor.is_none() {
                self.move_to([self.start[0], self.start[1]]);
                return false;
            }
            let cursor = cursor.unwrap();
            self.follow(cursor);
            if pressed && unsafe { GetCapture() } == self.hwnd() {
                return true;
            }
            self.finish(cursor);
            false
        }
    }

    impl Drop for Drag {
        fn drop(&mut self) {
            if self.window != 0 {
                unsafe {
                    let _ = RemoveWindowSubclass(self.hwnd(), Some(moving), 1);
                }
            }
        }
    }

    pub fn handle(active: &mut Option<Drag>, response: &egui::Response, mini: bool) {
        use egui::ViewportCommand as Cmd;
        let ctx = &response.ctx;
        if response.drag_started_by(egui::PointerButton::Primary) && active.is_none() {
            *active = Drag::begin(response);
            if active.is_none() {
                ctx.send_viewport_cmd(Cmd::StartDrag);
                return;
            }
            // egui-winit stores this limit in physical pixels.
            ctx.send_viewport_cmd(Cmd::MinInnerSize(Vec2::ZERO));
        }
        if let Some(drag) = active {
            if !drag.update(ctx) {
                *active = None;
                ctx.send_viewport_cmd(Cmd::MinInnerSize(if mini {
                    Vec2::new(540., 66.)
                } else {
                    Vec2::new(860., 650.)
                }));
            }
            ctx.request_repaint();
        }
    }

    #[test]
    fn cross_screen_grip_and_work_areas() {
        let start = [160, 120, 1160, 825];
        let end = landing(
            start,
            [430, 22],
            [3200, 180],
            [1920, 0, 3072, 1800],
            120,
            240,
        );
        assert_eq!(end, [2340, 136, 2320, 1650]);
        assert_eq!(
            landing(end, [860, 44], [590, 142], [0, 0, 1920, 1020], 240, 120),
            start
        );
        assert_eq!(
            landing(
                start,
                [430, 22],
                [-2, -120],
                [-3072, -200, 3072, 1800],
                120,
                240
            ),
            [-2320, -164, 2320, 1650]
        );
        assert_eq!(
            landing(
                [0, 0, 1475, 165],
                [60, 26],
                [8, 1040],
                [0, 0, 1920, 1020],
                240,
                120
            ),
            [0, 937, 738, 83]
        );
    }
}

mod top_strip {
    use super::egui;
    use windows::Win32::{
        Foundation::HWND,
        Graphics::Gdi::*,
        UI::WindowsAndMessaging::{GetWindowThreadProcessId, ShowWindow, SW_HIDE},
    };

    // The GL backbuffer can be opaque on Windows. Let Windows clip the surface
    // itself so neither the bottom corners nor unused menu space can turn black.
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Shape {
        width: i32,
        height: i32,
        radius: i32,
        menus: [Option<[i32; 4]>; 2],
    }

    impl Shape {
        fn new(width: i32, scale: f32, menus: [Option<egui::Rect>; 2]) -> Self {
            let px = |value: f32| (value * scale).round() as i32;
            Self {
                width,
                height: px(34.),
                radius: px(10.),
                menus: menus.map(|rect| {
                    rect.map(|r| [px(r.left()), px(r.top()), px(r.right()), px(r.bottom())])
                }),
            }
        }

        unsafe fn region(self) -> HRGN {
            let r = self.radius;
            let shape = CreateRectRgn(0, 0, self.width, self.height);
            let bar = CreateRoundRectRgn(0, -r, self.width + 1, self.height + 1, r * 2, r * 2);
            CombineRgn(shape, shape, bar, RGN_AND);
            let _ = DeleteObject(bar);
            let diameter = (r as f32 * 1.6).round() as i32;
            for [x, y, right, bottom] in self.menus.into_iter().flatten() {
                let panel = CreateRoundRectRgn(x, y, right + 1, bottom + 1, diameter, diameter);
                CombineRgn(shape, shape, panel, RGN_OR);
                let _ = DeleteObject(panel);
            }
            shape
        }
    }

    #[derive(Default)]
    pub struct Surface(Option<(isize, Shape)>);
    impl Surface {
        pub fn clip(&mut self, raw: isize, width: i32, scale: f32, menus: [Option<egui::Rect>; 2]) {
            let geometry = Shape::new(width, scale, menus);
            if self.0 == Some((raw, geometry)) {
                return;
            }
            unsafe {
                let rgn = geometry.region();
                if SetWindowRgn(HWND(raw as *mut _), rgn, true) != 0 {
                    // Windows owns the region after SetWindowRgn succeeds.
                    self.0 = Some((raw, geometry));
                } else {
                    let _ = DeleteObject(rgn);
                }
            }
        }

        pub fn hide(&mut self) {
            if let Some((raw, _)) = self.0.take() {
                let window = HWND(raw as *mut _);
                unsafe {
                    let mut pid = 0;
                    GetWindowThreadProcessId(window, Some(&mut pid));
                    if pid == std::process::id() {
                        let _ = ShowWindow(window, SW_HIDE);
                    }
                }
            }
        }
    }

    #[test]
    fn strip_clips_both_lower_corners_and_only_exposes_the_open_menu() {
        for scale in [1., 1.25, 2.5] {
            let w = (526.0_f32 * scale).round() as i32;
            let panel = egui::Rect::from_min_size(egui::pos2(8., 39.), egui::vec2(194., 248.));
            let shape = Shape::new(w, scale, [Some(panel), None]);
            let last = shape.height - 1;
            unsafe {
                let mask = shape.region();
                for x in [0, w - 1] {
                    assert!(PtInRegion(mask, x, 0).as_bool());
                    assert!(!PtInRegion(mask, x, last).as_bool());
                }
                assert!(PtInRegion(mask, w / 2, last).as_bool());
                assert!(PtInRegion(mask, (50. * scale) as i32, (75. * scale) as i32).as_bool());
                assert!(!PtInRegion(mask, w - 1, (75. * scale) as i32).as_bool());
                let _ = DeleteObject(mask);
            }
        }
    }

    pub fn rect([x, y, w, _]: [i32; 4], scale: f32) -> [i32; 4] {
        let width = ((526. * scale).round() as i32).min(w);
        [x + (w - width) / 2, y, width, (34. * scale).round() as i32]
    }
    pub fn in_trigger(screen: [i32; 4], bar: [i32; 4], point: [i32; 2]) -> bool {
        super::desktop::contains([bar[0], screen[1], bar[2], 4], point)
    }
}

mod screen_menu {
    use super::*;
    pub const BAR_OPTIONS: [&str; 3] = ["移到顶部时显示", "始终显示控制栏", "始终隐藏控制栏"];

    pub fn bar_popup_id() -> egui::Id {
        egui::Id::new("full_screen_bar_options")
    }

    // Only change the control bar here. The display picker and its preview
    // belong to the recording mode menu.
    pub fn bar_menu(ui: &egui::Ui, button: &egui::Response, selected: usize) -> Option<usize> {
        let id = bar_popup_id();
        if button.clicked() {
            ui.memory_mut(|m| m.toggle_popup(id));
        }
        let r = button.rect;
        let anchor = r.with_min_x(r.right() - 174.).with_max_y(r.bottom() + 9.);
        let target = button.clone().with_new_rect(anchor);
        let mut choice = None;
        egui::popup::popup_below_widget(
            ui,
            id,
            &target,
            egui::popup::PopupCloseBehavior::CloseOnClickOutside,
            |ui| {
                ui.spacing_mut().item_spacing.y = 2.;
                let pal = surface(ui);
                for (index, label) in BAR_OPTIONS.iter().enumerate() {
                    let row = ui.allocate_space(Vec2::new(ui.available_width(), 32.)).1;
                    let res = hit(ui, row, id.with(index), label, true);
                    let checked = index == selected;
                    if res.hovered() || checked {
                        ui.painter().rect_filled(
                            row,
                            5.,
                            if checked { pal.selected } else { pal.hover },
                        );
                    }
                    if checked {
                        icon(ui, middle(row, row.left() + 6., 16., 16.), 23, pal.accent);
                    }
                    label_mid(
                        ui.painter(),
                        row.left_center() + Vec2::new(30., 0.),
                        label,
                        13.,
                        if checked { pal.accent } else { pal.text },
                    );
                    outline(ui, row, &res);
                    if res.clicked() {
                        choice = Some(index);
                    }
                }
            },
        );
        if choice.is_some() {
            ui.memory_mut(|m| m.close_popup());
        }
        choice
    }

    pub const PRESETS: [(i32, i32); 9] = [
        (320, 240),
        (480, 268),
        (480, 360),
        (640, 360),
        (640, 480),
        (848, 480),
        (1024, 768),
        (1280, 720),
        (1920, 1080),
    ];
    const LABELS: [&str; 6] = [
        "选择录制区域",
        "矩形窗口",
        "全屏",
        "固定窗口",
        "追随鼠标",
        "仅音频",
    ];
    #[derive(Clone)]
    pub enum Action {
        Pick,
        Rect([i32; 4]),
        Full(String),
        Find,
        Window(desktop::Target),
        Crop(desktop::Target),
        WindowAudio,
        Follow([i32; 2]),
        Audio,
        Custom(bool),
        Bar(usize),
        Heading,
    }
    pub fn active(s: &Settings) -> usize {
        match s.mode {
            0 if s.follows() => 4,
            0 => 1,
            1 => 2,
            2 => 3,
            4 => 5,
            _ => 99,
        }
    }
    pub struct Menu {
        pub branch: Option<usize>,
        pub top: bool,
        pub at: egui::Pos2,
        pub windows: Vec<desktop::Target>,
        pub screens: Vec<desktop::Monitor>,
        pub panels: [Option<egui::Rect>; 2],
    }
    pub fn desktop_screens() -> Vec<desktop::Monitor> {
        let mut list = desktop::monitors();
        list.sort_by_key(|m| (!m.primary, m.name.clone()));
        list
    }
    pub fn caption(i: usize, m: &desktop::Monitor) -> String {
        let [_, _, w, h] = m.rect;
        format!("显示器 {}     {w} × {h}", i + 1)
    }
    impl Menu {
        pub fn new(top: bool, at: egui::Pos2, branch: Option<usize>) -> Self {
            Self {
                branch,
                top,
                at,
                windows: desktop::windows(),
                screens: desktop_screens(),
                panels: [None; 2],
            }
        }
        fn items(&self, s: &Settings, b: usize) -> Vec<(String, bool, Action)> {
            use self::Action::*;
            let mut list = vec![];
            match b {
                1 | 4 => {
                    if b == 1 {
                        list.push(("选择录制区域".into(), false, Pick));
                    }
                    for (w, h) in PRESETS {
                        if b == 1 && w == 480 {
                            continue;
                        }
                        let ratio = if w * 3 == h * 4 { "4:3" } else { "16:9" };
                        let on = if b == 1 {
                            s.mode == 0 && !s.follows() && s.rect[2..] == [w, h]
                        } else {
                            s.follow_size == [w, h]
                        };
                        let action = if b == 1 {
                            let position = desktop::mouse_pos().unwrap_or([s.rect[0], s.rect[1]]);
                            let world = desktop::screen("*").unwrap_or(s.rect);
                            Rect(picker::preset([w, h], position, &self.screens, world))
                        } else {
                            Follow([w, h])
                        };
                        list.push((format!("{w} × {h}     ({ratio})"), on, action));
                    }
                    if b == 4 {
                        let r = self
                            .screens
                            .iter()
                            .find(|m| m.name == s.monitor || (s.monitor.is_empty() && m.primary))
                            .map(|m| m.rect)
                            .unwrap_or([0, 0, 1920, 1080]);
                        list.push((
                            "全屏".into(),
                            s.follow_size == [r[2], r[3]],
                            Follow([r[2], r[3]]),
                        ));
                    }
                    list.push(("自定义尺寸…".into(), false, Custom(b == 4)));
                    if b == 1 && !s.history.is_empty() {
                        list.push(("历史尺寸".into(), false, Heading));
                        for &r in s.history.iter().take(5) {
                            let [x, y, w, h] = r;
                            list.push((format!("{w} × {h}    ·    ({x}, {y})"), false, Rect(r)));
                        }
                    }
                }
                2 => {
                    list.push(("全部显示器".into(), s.monitor == "*", Full("*".into())));
                    for (i, m) in self.screens.iter().enumerate() {
                        let id = if m.primary {
                            String::new()
                        } else {
                            m.name.clone()
                        };
                        list.push((caption(i, m), s.monitor == id, Full(id)));
                    }
                    list.push(("全屏控制栏".into(), false, Heading));
                    for (i, label) in BAR_OPTIONS.iter().enumerate() {
                        list.push((label.to_string(), s.bar_mode == i, Bar(i)));
                    }
                }
                3 => {
                    list.push(("选择一个固定窗口作为录制区域".into(), false, Find));
                    list.push(("仅录制所选固定窗口音频".into(), s.window_audio, WindowAudio));
                    if let Some(target) = self.windows.iter().find(|w| Some(w.id) == s.window_id) {
                        list.push(("在此窗口内框选".into(), false, Crop(target.clone())));
                    }
                    list.push(("可用窗口".into(), false, Heading));
                    for t in &self.windows {
                        list.push((
                            t.title.clone(),
                            s.window_id == Some(t.id),
                            Window(t.clone()),
                        ));
                    }
                }
                _ => {}
            }
            list
        }
        pub fn draw(
            &mut self,
            ctx: &egui::Context,
            s: &Settings,
            locked: bool,
        ) -> (bool, Option<Action>, Option<String>) {
            let at = self.at;
            let mut choice = None;
            let mut hovered_screen = None;
            let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            let root = ctx.screen_rect();
            let pointer = ctx.input(|i| i.pointer.hover_pos());
            let clicked = ctx.input(|i| i.pointer.primary_clicked());
            let row = 40.;
            let width = 186.;
            let left = egui::Rect::from_min_size(at, Vec2::new(width, row * 6.));
            self.panels = [Some(left.expand(4.)), None];
            let mut hit = pointer.is_some_and(|p| left.contains(p));
            egui::Area::new(egui::Id::new(("screen_modes", self.top)))
                .fade_in(false)
                .order(egui::Order::Foreground)
                .movable(false)
                .constrain(false)
                .fixed_pos(egui::Pos2::ZERO)
                .show(ctx, |ui| {
                    ui.set_min_size(root.size());
                    ui.interact(root, egui::Id::new("catch_menu_outside"), Sense::click());
                    let p = ui.painter().clone();
                    p.rect(
                        left.expand(4.),
                        8.,
                        surface(ui).panel,
                        Stroke::new(1_f32, surface(ui).border),
                    );
                    for i in 0..6 {
                        let r = egui::Rect::from_min_size(
                            at + Vec2::new(0., row * i as f32),
                            Vec2::new(width, row),
                        );
                        let hover = pointer.is_some_and(|pt| r.contains(pt));
                        let sub = (1..=4).contains(&i);
                        if hover {
                            self.branch = sub.then_some(i);
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            if clicked {
                                choice = match i {
                                    0 | 1 => Some(Action::Pick),
                                    2 => Some(Action::Full(s.monitor.clone())),
                                    3 => Some(Action::Find),
                                    4 => Some(Action::Follow(s.follow_size)),
                                    5 => Some(Action::Audio),
                                    _ => None,
                                };
                            }
                        }
                        let active = active(s) == i;
                        if hover || self.branch == Some(i) || active {
                            p.rect_filled(
                                r.shrink(1.),
                                5.,
                                if hover || self.branch == Some(i) {
                                    surface(ui).hover
                                } else {
                                    surface(ui).selected
                                },
                            );
                        }
                        let col = if active {
                            surface(ui).accent
                        } else {
                            surface(ui).text
                        };
                        icon(
                            ui,
                            egui::Rect::from_min_size(
                                r.min + Vec2::new(12., 11.),
                                Vec2::splat(18.),
                            ),
                            [14, 12, 0, 22, 13, 15][i],
                            col,
                        );
                        paint_label(
                            &p,
                            r.left_center() + Vec2::new(42., 0.),
                            Align2::LEFT_CENTER,
                            LABELS[i],
                            FontId::proportional(13.5),
                            col,
                        );
                        if sub {
                            let c = r.right_center() - Vec2::new(13., 0.);
                            for side in [-4., 4.] {
                                p.line_segment(
                                    [c + Vec2::new(-3., side), c + Vec2::new(1., 0.)],
                                    Stroke::new(1.4_f32, col),
                                );
                            }
                        }
                        if i == 0 || i == 4 {
                            p.hline(
                                r.x_range(),
                                r.bottom(),
                                Stroke::new(1_f32, surface(ui).border),
                            );
                        }
                    }
                    if let Some(branch) = self.branch {
                        let rows = self.items(s, branch);
                        let rh = 30.;
                        let available = (root.height() - at.y - 14.).max(100.);
                        let height = (rh * rows.len() as f32).min(available);
                        let y = (at.y + row * branch as f32)
                            .min(root.bottom() - height - 9.)
                            .max(at.y);
                        let panel = egui::Rect::from_min_size(
                            egui::pos2(left.right() + 4., y),
                            Vec2::new((root.right() - left.right() - 15.).min(294.), height),
                        );
                        self.panels[1] = Some(panel.expand(4.));
                        p.rect(
                            panel.expand(4.),
                            8.,
                            surface(ui).card,
                            Stroke::new(1_f32, surface(ui).border),
                        );
                        hit |= pointer.is_some_and(|pt| panel.expand(4.).contains(pt));
                        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(panel), |ui| {
                            ui.spacing_mut().item_spacing.y = 0.;
                            egui::ScrollArea::vertical()
                                .id_salt(("branch", branch))
                                .max_height(height)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for (label, checked, action) in rows {
                                        let (r, _) = ui.allocate_exact_size(
                                            Vec2::new(ui.available_width(), rh),
                                            Sense::hover(),
                                        );
                                        let q = ui
                                            .painter()
                                            .with_clip_rect(panel.intersect(ui.clip_rect()));
                                        let header = matches!(action, Action::Heading);
                                        let hover = !header
                                            && pointer.is_some_and(|pos| {
                                                r.contains(pos) && panel.contains(pos)
                                            });
                                        if header {
                                            q.rect_filled(r, 0., surface(ui).panel);
                                        }
                                        if hover {
                                            q.rect_filled(r, 4., surface(ui).selected);
                                            if let Action::Full(id) = &action {
                                                hovered_screen = Some(id.clone());
                                            }
                                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                            if clicked {
                                                choice = Some(action.clone());
                                            }
                                        }
                                        if checked {
                                            icon(
                                                ui,
                                                egui::Rect::from_center_size(
                                                    r.left_center() + Vec2::new(13., 0.),
                                                    Vec2::splat(15.),
                                                ),
                                                23,
                                                surface(ui).accent,
                                            );
                                        }
                                        let col = if header {
                                            surface(ui).muted
                                        } else if checked {
                                            surface(ui).accent
                                        } else {
                                            surface(ui).text
                                        };
                                        paint_label(
                                            &q,
                                            r.left_center()
                                                + Vec2::new(if header { 10. } else { 28. }, 0.),
                                            Align2::LEFT_CENTER,
                                            &label,
                                            FontId::proportional(if header { 12.5 } else { 13.5 }),
                                            col,
                                        );
                                    }
                                });
                        });
                    }
                    if locked && !self.top {
                        let foot = egui::Rect::from_min_size(
                            left.left_bottom() + Vec2::new(-4., 7.),
                            Vec2::new(width + 6., 27.),
                        );
                        p.rect_filled(foot, 5., surface(ui).panel);
                        paint_label(
                            &p,
                            foot.center(),
                            Align2::CENTER_CENTER,
                            "停止录制后可切换目标",
                            FontId::proportional(12.5),
                            surface(ui).muted,
                        );
                    }
                });
            if clicked && !hit || ctx.input(|i| i.pointer.secondary_clicked()) {
                close = true;
            }
            (close || choice.is_some(), choice, hovered_screen)
        }
    }
}

// The selector has no GL surface. The native input window is almost invisible;
// four separate strips outline the target without ever covering its interior.
mod selection_ui {
    use super::{
        desktop,
        picker::{self, Pick, Selection},
        Color32, Duration, Instant,
    };
    use windows::{
        core::{w, HSTRING, PCWSTR},
        Win32::{
            Foundation::{BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
            Graphics::Gdi::*,
            UI::WindowsAndMessaging::*,
        },
    };
    type Bounds = [i32; 4];
    const CLASS: PCWSTR = w!("ScreenStudio.PickSurface.1");
    const EXIT: u32 = WM_APP + 19;
    const VEIL_ALPHA: u8 = 9;
    const TIP_COLOR: u32 = 0x332417;
    #[link(name = "user32")]
    extern "system" {
        fn SetCapture(window: HWND) -> HWND;
        fn ReleaseCapture() -> BOOL;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> HINSTANCE;
    }
    fn native_error(e: windows_core::Error) -> String {
        format!("选区窗口初始化失败，{e}")
    }
    fn colorref(c: Color32) -> u32 {
        c.r() as u32 | ((c.g() as u32) << 8) | ((c.b() as u32) << 16)
    }

    unsafe extern "system" fn paint(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let shade = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
                let brush = CreateSolidBrush(COLORREF(shade));
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                FillRect(dc, &r, brush);
                let _ = DeleteObject(brush);
                if shade == TIP_COLOR {
                    let mut label = [0u16; 320];
                    let n = GetWindowTextW(hwnd, &mut label) as usize;
                    let height = r.bottom.max(1);
                    let font = CreateFontW(
                        -(height * 43 / 100),
                        0,
                        0,
                        0,
                        500,
                        0,
                        0,
                        0,
                        1,
                        0,
                        0,
                        5,
                        0,
                        w!("Microsoft YaHei"),
                    );
                    let old = SelectObject(dc, font);
                    SetBkMode(dc, TRANSPARENT);
                    SetTextColor(dc, COLORREF(0xffffff));
                    r.left += height / 3;
                    r.right -= height / 3;
                    DrawTextW(
                        dc,
                        &mut label[..n],
                        &mut r,
                        DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                    SelectObject(dc, old);
                    let _ = DeleteObject(font);
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_CLOSE | WM_DISPLAYCHANGE | WM_CANCELMODE | WM_KILLFOCUS => {
                let _ = PostMessageW(hwnd, EXIT, WPARAM(0), LPARAM(0));
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    struct Popup {
        h: HWND,
    }
    impl Popup {
        fn new(input: bool, alpha: u8) -> Result<Self, String> {
            static REGISTER: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                REGISTER
                    .get_or_init(|| {
                        let spec = WNDCLASSW {
                            hInstance: instance,
                            lpszClassName: CLASS,
                            lpfnWndProc: Some(paint),
                            hCursor: LoadCursorW(None, IDC_CROSS).map_err(native_error)?,
                            ..Default::default()
                        };
                        if RegisterClassW(&spec) == 0 {
                            return Err(native_error(windows_core::Error::from_win32()));
                        }
                        Ok(())
                    })
                    .clone()?;
                let mut flags = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW;
                if !input {
                    flags |= WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
                }
                let h = CreateWindowExW(
                    flags,
                    CLASS,
                    w!(""),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    instance,
                    None,
                )
                .map_err(native_error)?;
                let popup = Self { h };
                // The window stays hidden if Windows cannot apply translucency.
                SetLayeredWindowAttributes(h, COLORREF(0), alpha, LWA_ALPHA)
                    .map_err(native_error)?;
                Ok(popup)
            }
        }
        fn show(&self, [x, y, w, h]: Bounds, color: u32) -> Result<(), String> {
            unsafe {
                let changed =
                    SetWindowLongPtrW(self.h, GWLP_USERDATA, color as isize) != color as isize;
                SetWindowPos(
                    self.h,
                    HWND_TOPMOST,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
                .map_err(native_error)?;
                if changed {
                    let _ = InvalidateRect(self.h, None, false);
                }
                let _ = UpdateWindow(self.h);
            }
            Ok(())
        }
        fn hide(&self) {
            unsafe {
                let _ = ShowWindow(self.h, SW_HIDE);
            }
        }
    }
    impl Drop for Popup {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.h);
            }
        }
    }

    pub fn strips([x, y, w, h]: Bounds, p: i32) -> [Bounds; 4] {
        [
            [x - p, y - p, w + p * 2, p],
            [x - p, y + h, w + p * 2, p],
            [x - p, y, p, h],
            [x + w, y, p, h],
        ]
    }
    pub struct Outline {
        edges: [Popup; 4],
        last: Option<(Bounds, i32, u32)>,
    }
    impl Outline {
        pub fn new() -> Result<Self, String> {
            Ok(Self {
                edges: [
                    Popup::new(false, 255)?,
                    Popup::new(false, 255)?,
                    Popup::new(false, 255)?,
                    Popup::new(false, 255)?,
                ],
                last: None,
            })
        }
        pub fn update(&mut self, area: Bounds, pad: i32, color: Color32) -> Result<(), String> {
            let key = (area, pad, colorref(color));
            if self.last == Some(key) {
                return Ok(());
            }
            for (edge, r) in self.edges.iter().zip(strips(area, pad)) {
                edge.show(r, key.2)?;
            }
            self.last = Some(key);
            Ok(())
        }
        fn clear(&mut self) {
            if self.last.take().is_some() {
                for edge in &self.edges {
                    edge.hide();
                }
            }
        }
    }
    // A full-screen border has to lie inside the display. The normal region
    // frame is outside the selected area, which would put it on the next screen.
    const DISPLAY_RED: Color32 = Color32::from_rgb(255, 38, 52);
    fn display_areas(id: &str, monitors: &[desktop::Monitor]) -> Vec<Bounds> {
        monitors
            .iter()
            .filter(|m| {
                id == "*"
                    || if id.is_empty() {
                        m.primary
                    } else {
                        m.name == id
                    }
            })
            .map(|m| m.rect)
            .collect()
    }

    #[derive(Default)]
    pub struct DisplayPreview {
        frames: Vec<Outline>,
        hovered: Option<Vec<Bounds>>,
        confirmed: Option<(Vec<Bounds>, Instant)>,
        shown: Vec<Bounds>,
    }
    impl DisplayPreview {
        pub fn hover(&mut self, id: &str, monitors: &[desktop::Monitor]) {
            self.confirmed = None;
            self.hovered = Some(display_areas(id, monitors));
        }
        pub fn confirm(&mut self, id: &str, monitors: &[desktop::Monitor]) {
            self.hovered = None;
            self.confirmed = Some((
                display_areas(id, monitors),
                Instant::now() + Duration::from_millis(900),
            ));
        }
        pub fn visible(&self) -> bool {
            !self.frames.is_empty()
        }
        pub fn clear(&mut self) {
            *self = Self::default();
        }
        pub fn before_capture(&mut self) {
            let visible = self.visible();
            self.clear();
            if visible {
                flush();
            }
        }
        pub fn update(&mut self, now: Instant) -> Result<(), String> {
            if self.confirmed.as_ref().is_some_and(|(_, end)| now >= *end) {
                self.confirmed = None;
            }
            let hovered = self.hovered.take();
            let target = hovered
                .as_deref()
                .or_else(|| self.confirmed.as_ref().map(|(rects, _)| rects.as_slice()))
                .unwrap_or_default();
            if target == self.shown {
                return Ok(());
            }
            self.frames.truncate(target.len());
            for (i, &rect) in target.iter().enumerate() {
                if i == self.frames.len() {
                    self.frames.push(Outline::new()?);
                }
                let [x, y, w, h] = rect;
                let p = (3. * desktop::scale_at(rect, 1.)).round().clamp(3., 9.) as i32;
                self.frames[i].update([x + p, y + p, w - 2 * p, h - 2 * p], p, DISPLAY_RED)?;
            }
            self.shown = target.to_vec();
            Ok(())
        }
    }

    #[test]
    fn preview_uses_individual_displays_including_negative_origins() {
        let a = [0, 0, 1920, 1080];
        let b = [-3072, -320, 3072, 1920];
        let monitors = [
            desktop::Monitor {
                name: "second".into(),
                rect: b,
                primary: false,
            },
            desktop::Monitor {
                name: "main".into(),
                rect: a,
                primary: true,
            },
        ];
        assert_eq!(display_areas("", &monitors), [a]);
        assert_eq!(display_areas("second", &monitors), [b]);
        assert_eq!(display_areas("*", &monitors), [b, a]);
        assert!(display_areas("unplugged", &monitors).is_empty());
    }

    #[test]
    #[ignore = "requires an interactive desktop for the control bar"]
    fn native_bar_has_clipped_corners_and_hides_before_drop() {
        let window = Popup::new(false, 255).unwrap();
        let mut surface = super::top_strip::Surface::default();
        for scale in [1.25, 2.5] {
            let width = (526.0_f32 * scale).round() as i32;
            let height = (34. * scale).round() as i32;
            window.show([0, 0, width, height], 0xFFFFFF).unwrap();
            surface.clip(window.h.0 as isize, width, scale, [None, None]);
            unsafe {
                let region = CreateRectRgn(0, 0, 0, 0);
                GetWindowRgn(window.h, region);
                assert!(!PtInRegion(region, 0, height - 1).as_bool());
                assert!(!PtInRegion(region, width - 1, height - 1).as_bool());
                assert!(PtInRegion(region, width / 2, height - 1).as_bool());
                let _ = DeleteObject(region);
                assert!(IsWindowVisible(window.h).as_bool());
                surface.hide();
                assert!(!IsWindowVisible(window.h).as_bool());
            }
        }
    }

    #[test]
    #[ignore = "shows the red border on the attached displays"]
    fn native_display_preview() {
        #[link(name = "user32")]
        extern "system" {
            fn SetThreadDpiAwarenessContext(context: isize) -> isize;
        }
        let old = unsafe { SetThreadDpiAwarenessContext(-4) };
        let screens = desktop::monitors();
        assert!(!screens.is_empty());
        let mut preview = DisplayPreview::default();
        preview.hover("*", &screens);
        preview.update(Instant::now()).unwrap();
        assert_eq!(preview.frames.len(), screens.len());
        for (frame, screen) in preview.frames.iter().zip(&screens) {
            let [x, y, w, h] = screen.rect;
            let (_, p, _) = frame.last.unwrap();
            let expected = [
                [x, y, w, p],
                [x, y + h - p, w, p],
                [x, y + p, p, h - 2 * p],
                [x + w - p, y + p, p, h - 2 * p],
            ];
            for (edge, bounds) in frame.edges.iter().zip(expected) {
                unsafe {
                    let mut r = RECT::default();
                    GetWindowRect(edge.h, &mut r).unwrap();
                    assert_eq!([r.left, r.top, r.right - r.left, r.bottom - r.top], bounds);
                    assert!(IsWindowVisible(edge.h).as_bool());
                    assert_eq!(
                        GetWindowLongPtrW(edge.h, GWLP_USERDATA) as u32,
                        colorref(DISPLAY_RED)
                    );
                    let flags = WINDOW_EX_STYLE(GetWindowLongW(edge.h, GWL_EXSTYLE) as u32);
                    assert!(flags.contains(WS_EX_NOACTIVATE | WS_EX_TRANSPARENT));
                }
            }
            println!("inside {:?}, {} px", screen.rect, p);
        }
        preview.update(Instant::now()).unwrap();
        assert!(!preview.visible());
        preview.confirm("", &screens);
        preview.update(Instant::now()).unwrap();
        assert_eq!(preview.frames.len(), 1);
        preview
            .update(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert!(!preview.visible());
        preview.confirm("*", &screens);
        preview.update(Instant::now()).unwrap();
        let handle = preview.frames[0].edges[0].h;
        preview.before_capture();
        assert!(!unsafe { IsWindow(handle).as_bool() });
        unsafe {
            SetThreadDpiAwarenessContext(old);
        }
    }

    pub fn intersect(a: Bounds, b: Bounds) -> bool {
        a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
    }
    pub fn main_window() -> Option<isize> {
        unsafe extern "system" fn find(h: HWND, param: LPARAM) -> BOOL {
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if pid == std::process::id() && desktop::title(h.0 as isize) == "Screen Studio" {
                *(param.0 as *mut isize) = h.0 as isize;
                return BOOL(0);
            }
            BOOL(1)
        }
        let mut handle = 0isize;
        unsafe {
            let _ = EnumWindows(Some(find), LPARAM(std::ptr::addr_of_mut!(handle) as isize));
        }
        (handle != 0).then_some(handle)
    }
    pub fn rect(h: isize) -> Option<Bounds> {
        let mut r = RECT::default();
        unsafe {
            GetWindowRect(HWND(h as *mut _), &mut r).ok()?;
        }
        Some([r.left, r.top, r.right - r.left, r.bottom - r.top])
    }
    pub fn overlaps(bounds: Bounds) -> bool {
        main_window().is_some_and(|raw| unsafe {
            let h = HWND(raw as *mut _);
            IsWindowVisible(h).as_bool()
                && !IsIconic(h).as_bool()
                && rect(raw).is_some_and(|r| intersect(r, bounds))
        })
    }
    pub fn flush() {
        #[link(name = "dwmapi")]
        extern "system" {
            fn DwmFlush() -> i32;
        }
        unsafe {
            DwmFlush();
        }
    }
    pub fn minimize() {
        if let Some(raw) = main_window() {
            unsafe {
                let _ = ShowWindow(HWND(raw as *mut _), SW_SHOWMINNOACTIVE);
            }
        }
    }
    pub fn restore() {
        if let Some(raw) = main_window() {
            unsafe {
                let h = HWND(raw as *mut _);
                let _ = ShowWindow(
                    h,
                    if IsIconic(h).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    },
                );
                let _ = SetForegroundWindow(h);
            }
        }
    }
    pub fn temporarily_hide() -> Result<isize, String> {
        let raw = main_window().ok_or("找不到 Screen Studio 主窗口")?;
        unsafe {
            let h = HWND(raw as *mut _);
            let _ = ShowWindow(h, SW_HIDE);
            if IsWindowVisible(h).as_bool() {
                return Err("主窗口未能隐藏，请重试".into());
            }
        }
        Ok(raw)
    }
    pub fn reveal(raw: isize, minimized: bool) {
        unsafe {
            let _ = ShowWindowAsync(
                HWND(raw as *mut _),
                if minimized {
                    SW_SHOWMINNOACTIVE
                } else {
                    SW_SHOWNA
                },
            );
        }
    }

    pub fn tip_rect(pt: [i32; 2], monitor: Bounds, scale: f32, chars: usize) -> Bounds {
        let [x, y, w, h] = monitor;
        let gap = (18. * scale) as i32;
        let width = ((chars as f32 * 13.5 + 28.).clamp(228., 530.) * scale).round() as i32;
        let width = width.min(w - 8);
        let height = (32. * scale).round() as i32;
        let left = (pt[0] + gap).clamp(x + 4, x + w - width - 4);
        let top = if pt[1] + gap + height < y + h {
            pt[1] + gap
        } else {
            pt[1] - gap - height
        };
        [left, top.clamp(y + 3, y + h - height - 3), width, height]
    }
    fn tooltip(
        tip: &Popup,
        mouse: [i32; 2],
        screen: Bounds,
        scale: f32,
        caption: &str,
    ) -> Result<(), String> {
        let units = caption
            .chars()
            .map(|c| if c.is_ascii() { 0.62 } else { 1.0 })
            .sum::<f32>()
            .ceil() as usize;
        unsafe {
            SetWindowTextW(tip.h, &HSTRING::from(caption)).map_err(native_error)?;
            let _ = InvalidateRect(tip.h, None, false);
        }
        tip.show(tip_rect(mouse, screen, scale, units), TIP_COLOR)
    }
    pub fn pick(kind: Pick, intent: Option<super::Intent>) -> Result<Selection, String> {
        let world = desktop::screen("*")?;
        let monitors: Vec<_> = desktop::monitors()
            .iter()
            .map(|m| (m.rect, desktop::scale_at(m.rect, 1.)))
            .collect();
        let mut targets = if matches!(kind, Pick::Window) {
            desktop::windows()
        } else {
            Vec::new()
        };
        let mut refreshed = Instant::now();
        let veil = Popup::new(true, VEIL_ALPHA)?;
        let tip = Popup::new(false, 245)?;
        let mut frame = Outline::new()?;
        let instruction = match intent {
            Some(super::Intent::Record) => "单击后开始录制",
            Some(super::Intent::Snapshot) => "单击后截图",
            None => "单击选定",
        };
        let mut from = None;
        let mut down = None;
        let mut rejected = false;
        let mut mouse = desktop::mouse_pos().ok_or("无法获取鼠标位置")?;
        let mut last = None;
        let mut seen_focus = false;
        veil.show(world, 0)?;
        unsafe {
            let _ = SetForegroundWindow(veil.h);
            let _ = SetCursor(LoadCursorW(None, IDC_CROSS).map_err(native_error)?);
            SetTimer(veil.h, 1, 80, None);
        }
        loop {
            if last != Some(mouse) {
                let (screen, scale) = monitors
                    .iter()
                    .copied()
                    .find(|(r, _)| desktop::contains(*r, mouse))
                    .unwrap_or((world, 1.));
                let (bounds, message) = match &kind {
                    Pick::Window => {
                        if refreshed.elapsed() >= Duration::from_millis(350) {
                            targets = desktop::windows();
                            refreshed = Instant::now();
                        }
                        if let Some(t) = picker::under(&targets, mouse) {
                            let [_, _, w, h] = t.client;
                            let label: String = t.title.chars().take(24).collect();
                            (
                                Some(t.client),
                                format!("{label}  ·  {w} × {h}   {instruction}   Esc 取消"),
                            )
                        } else {
                            (None, "单击选择窗口    右键或 Esc 取消".into())
                        }
                    }
                    other => {
                        let limits = if let Pick::Part(t) = other {
                            let Some(rect) = desktop::client_rect(t.id) else {
                                return Ok(Selection::Cancel);
                            };
                            rect
                        } else {
                            world
                        };
                        if let Some(origin) = from {
                            let area = picker::drag_area(origin, mouse, limits);
                            (
                                Some(area),
                                format!("{} × {}    松开确定    Esc 取消", area[2], area[3]),
                            )
                        } else if matches!(kind, Pick::Part(_)) {
                            (Some(limits), "在蓝框内拖动选择    右键或 Esc 取消".into())
                        } else if rejected {
                            (None, "选区太小，请重新拖动    Esc 取消".into())
                        } else {
                            (None, "拖动选择录制区域    右键或 Esc 取消".into())
                        }
                    }
                };
                if let Some(r) = bounds.filter(|r| r[2] > 0 && r[3] > 0) {
                    frame.update(
                        r,
                        (2. * scale).round().max(2.) as i32,
                        Color32::from_rgb(0, 122, 255),
                    )?;
                } else {
                    frame.clear();
                }
                tooltip(&tip, mouse, screen, scale, &message)?;
                last = Some(mouse);
            }
            let mut msg = MSG::default();
            unsafe {
                if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                    return Ok(Selection::Cancel);
                }
                if msg.hwnd == veil.h {
                    match msg.message {
                        EXIT | WM_RBUTTONUP | WM_CLOSE => return Ok(Selection::Cancel),
                        WM_KEYDOWN | WM_SYSKEYDOWN if msg.wParam.0 == 27 => {
                            return Ok(Selection::Cancel)
                        }
                        WM_TIMER => {
                            let focused = GetForegroundWindow() == veil.h;
                            if seen_focus && !focused {
                                return Ok(Selection::Cancel);
                            }
                            seen_focus |= focused;
                            if super::GetAsyncKeyState(0x1b) < 0 {
                                return Ok(Selection::Cancel);
                            }
                            if matches!(kind, Pick::Window)
                                && refreshed.elapsed() >= Duration::from_millis(350)
                            {
                                last = None;
                            }
                        }
                        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE => {
                            // Mouse messages use client coordinates, including on monitors left of the primary.
                            let packed = msg.lParam.0;
                            mouse = [
                                world[0] + packed as i16 as i32,
                                world[1] + (packed >> 16) as i16 as i32,
                            ];
                            if msg.message == WM_LBUTTONDOWN {
                                SetCapture(veil.h);
                                let inside = match &kind {
                                    Pick::Part(t) => desktop::client_rect(t.id)
                                        .is_some_and(|r| desktop::contains(r, mouse)),
                                    _ => true,
                                };
                                if inside {
                                    from = Some(mouse);
                                }
                                down = picker::under(&targets, mouse).map(|t| t.id);
                                last = None;
                            }
                            if msg.message == WM_LBUTTONUP {
                                let _ = ReleaseCapture();
                                let Some(a) = from.take() else {
                                    continue;
                                };
                                last = None;
                                if matches!(kind, Pick::Window) {
                                    if let Some(id) = down.take().filter(|id| {
                                        picker::under(&targets, mouse).is_some_and(|t| t.id == *id)
                                    }) {
                                        if let Some(t) =
                                            desktop::window(id.hwnd).filter(|t| t.id == id)
                                        {
                                            return Ok(Selection::Window(t, None));
                                        }
                                    }
                                    continue;
                                }
                                let limits = if let Pick::Part(t) = &kind {
                                    let Some(r) = desktop::client_rect(t.id) else {
                                        return Ok(Selection::Cancel);
                                    };
                                    r
                                } else {
                                    world
                                };
                                let area = picker::drag_area(a, mouse, limits);
                                if area[2] < 8 || area[3] < 8 {
                                    rejected = true;
                                    continue;
                                }
                                return Ok(if let Pick::Part(t) = kind {
                                    Selection::Window(
                                        t,
                                        Some([
                                            area[0] - limits[0],
                                            area[1] - limits[1],
                                            area[2],
                                            area[3],
                                        ]),
                                    )
                                } else {
                                    Selection::Area(area)
                                });
                            }
                        }
                        _ => {}
                    }
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Record,
    Snapshot,
}

mod picker {
    use super::*;
    use desktop::Target;
    type Bounds = [i32; 4];

    #[derive(Clone)]
    pub enum Pick {
        Area,
        Window,
        Part(Target),
    }

    pub enum Selection {
        Area(Bounds),
        Window(Target, Option<Bounds>),
        Cancel,
    }

    pub fn preset(
        [w, h]: [i32; 2],
        position: [i32; 2],
        monitors: &[desktop::Monitor],
        world: Bounds,
    ) -> Bounds {
        let display = monitors
            .iter()
            .find(|m| desktop::contains(m.rect, position) && m.rect[2] >= w && m.rect[3] >= h)
            .or_else(|| monitors.iter().find(|m| m.rect[2] >= w && m.rect[3] >= h))
            .map_or(world, |m| m.rect);
        [
            display[0] + (display[2] - w) / 2,
            display[1] + (display[3] - h) / 2,
            w,
            h,
        ]
    }
    pub fn bar_rect([x, y, w, h]: Bounds, screen: Bounds, scale: f32) -> Bounds {
        let [left, top, sw, sh] = screen;
        let bw = ((425. * scale) as i32).min(sw);
        let bh = ((42. * scale) as i32).min(sh);
        let gap = (5. * scale).ceil() as i32;
        let above = y - bh - gap;
        let below = y + h + gap;
        let by = if above >= top {
            above
        } else if below + bh <= top + sh {
            below
        } else {
            (y + gap).clamp(top, top + sh - bh)
        };
        [(x + (w - bw) / 2).clamp(left, left + sw - bw), by, bw, bh]
    }
    pub fn move_rect(area: Bounds, delta: [i32; 2], screen: Bounds, resize: bool) -> Bounds {
        let [left, top, sw, sh] = screen;
        let [x, y, w, h] = area;
        if resize {
            [
                x,
                y,
                (w + delta[0]).clamp(8, (left + sw - x).max(8)),
                (h + delta[1]).clamp(8, (top + sh - y).max(8)),
            ]
        } else {
            [
                (x + delta[0]).clamp(left, (left + sw - w).max(left)),
                (y + delta[1]).clamp(top, (top + sh - h).max(top)),
                w,
                h,
            ]
        }
    }
    #[derive(Clone, Copy)]
    pub struct Drag {
        pub point: [i32; 2],
        pub original: Bounds,
        pub resize: bool,
    }
    pub enum Command {
        Record,
        Pause,
        Snapshot,
        Reselect,
        Restore,
        Hide,
        Options,
    }

    pub struct Picker {
        reply: mpsc::Receiver<Result<Selection, String>>,
        root: isize,
    }
    impl Picker {
        pub fn new(
            kind: Pick,
            ctx: &egui::Context,
            intent: Option<Intent>,
        ) -> Result<Self, String> {
            let root = selection_ui::temporarily_hide()?;
            let (tx, reply) = mpsc::channel();
            let ui = ctx.clone();
            let launch = thread::Builder::new()
                .name("region-picker".into())
                .spawn(move || {
                    let result = std::panic::catch_unwind(|| selection_ui::pick(kind, intent))
                        .unwrap_or_else(|_| Err("区域选择已退出".into()));
                    let selected = matches!(result, Ok(Selection::Area(_) | Selection::Window(..)));
                    if tx.send(result).is_ok() {
                        selection_ui::reveal(root, selected);
                        ui.request_repaint();
                    }
                });
            if let Err(e) = launch {
                selection_ui::restore();
                return Err(e.to_string());
            }
            Ok(Self { reply, root })
        }
        pub fn poll(&self) -> Option<Result<Selection, String>> {
            match self.reply.try_recv() {
                Ok(s) => Some(s),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    selection_ui::reveal(self.root, false);
                    Some(Err("区域选择已退出".into()))
                }
            }
        }
    }

    pub fn viewport(title: &str, rect: Bounds, scale: f32) -> egui::ViewportBuilder {
        let [x, y, w, h] = rect;
        egui::ViewportBuilder::default()
            .with_title(title)
            .with_decorations(false)
            .with_transparent(true)
            .with_taskbar(false)
            .with_always_on_top()
            .with_clamp_size_to_monitor_size(false)
            .with_position([x as f32 / scale, y as f32 / scale])
            .with_inner_size([w as f32 / scale, h as f32 / scale])
            .with_resizable(false)
    }
    // Set the physical bounds of our own overlay so mixed DPI and negative origins agree with FFmpeg.
    pub fn place(title: &str, rect: Bounds, exclude: bool) -> Option<isize> {
        use windows::{
            core::HSTRING,
            Win32::{Foundation::RECT, UI::WindowsAndMessaging::*},
        };
        let [x, y, w, h] = rect;
        unsafe {
            let Ok(hwnd) = FindWindowW(None, &HSTRING::from(title)) else {
                return None;
            };
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != std::process::id() {
                return None;
            }
            let mut native = RECT::default();
            if GetWindowRect(hwnd, &mut native).is_ok()
                && [
                    native.left,
                    native.top,
                    native.right - native.left,
                    native.bottom - native.top,
                ] != rect
            {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            }
            let mut current = 0;
            if GetWindowDisplayAffinity(hwnd, &mut current).is_ok() && (current != 0) != exclude {
                let _ = SetWindowDisplayAffinity(
                    hwnd,
                    if exclude {
                        WDA_EXCLUDEFROMCAPTURE
                    } else {
                        WDA_NONE
                    },
                );
            }
            Some(hwnd.0 as isize)
        }
    }

    pub fn drag_area(a: [i32; 2], b: [i32; 2], limits: Bounds) -> Bounds {
        let [x, y, w, h] = limits;
        let (x0, x1) = (
            a[0].min(b[0]).clamp(x, x + w),
            a[0].max(b[0]).clamp(x, x + w),
        );
        let (y0, y1) = (
            a[1].min(b[1]).clamp(y, y + h),
            a[1].max(b[1]).clamp(y, y + h),
        );
        [x0, y0, x1 - x0, y1 - y0]
    }
    pub fn under(windows: &[Target], point: [i32; 2]) -> Option<&Target> {
        windows.iter().find(|w| desktop::contains(w.outer, point))
    }
}

fn window_entry(ui: &mut egui::Ui, t: &desktop::Target, selected: bool) -> egui::Response {
    let [x, y, w, h] = t.client;
    let (r, res) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 29.), Sense::click());
    if selected || res.hovered() {
        ui.painter().rect_filled(
            r,
            6.,
            if selected {
                surface(ui).selected
            } else {
                surface(ui).border
            },
        );
    }
    let name = egui::Rect::from_min_max(r.min, r.max - Vec2::new(106., 0.));
    let title = fit_text(
        ui.painter(),
        &t.title,
        FontId::proportional(13.5),
        name.width() - 18.,
    );
    label_mid(
        ui.painter(),
        r.left_center() + Vec2::new(9., 0.),
        &title,
        13.5,
        if selected {
            surface(ui).accent
        } else {
            surface(ui).text
        },
    );
    paint_label(
        ui.painter(),
        r.right_center() - Vec2::new(9., 0.),
        Align2::RIGHT_CENTER,
        &format!("{w} × {h}"),
        FontId::proportional(12.5),
        surface(ui).muted,
    );
    res.on_hover_text(format!(
        "{}   ·   ({x}, {y})   ·   PID {}",
        t.title, t.id.pid
    ))
}

// -60 dBFS to 0 dBFS. Attack immediately and let peaks fall smoothly.
fn meter_level(previous: f32, peak: f32, dt: f32) -> f32 {
    let target = (1. + peak.max(0.001).log10() / 3.).clamp(0., 1.);
    target.max(previous - dt * 2.8)
}

struct App {
    logo: egui::TextureHandle,
    wallpaper: egui::TextureHandle,
    live: liveview::View,
    preview_requested: bool,
    s: Settings,
    page: usize,
    rec: Option<Recorder>,
    preview: [Option<audio::Preview>; 2],
    display_levels: [f32; 2],
    in_tray: bool,
    settings: bool,
    tab: usize,
    status: String,
    frames: u32,
    shot: Option<PathBuf>,
    shot_sent: bool,
    files: Vec<(PathBuf, u64, SystemTime)>,
    selected: Option<PathBuf>,
    library_tab: usize,
    closing: bool,
    photo: Option<thread::JoinHandle<Result<PathBuf, String>>>,
    preview_bar: bool,
    large_preview: bool,
    picker: Option<picker::Picker>,
    native_frame: Option<selection_ui::Outline>,
    display_preview: selection_ui::DisplayPreview,
    title_drag: Option<title_drag::Drag>,
    after_pick: Option<Intent>,
    parked: bool,
    photo_minimized: bool,
    canvas: Option<annotation::Canvas>,
    menu: Option<screen_menu::Menu>,
    menu_since: u32,
    edge_until: Option<Instant>,
    edge_surface: top_strip::Surface,
    edge_dismissed: bool,
    edge_monitor: Option<[i32; 4]>,
    free_space: u64,
    show_frame: bool,
    frame_drag: Option<picker::Drag>,
    advanced: bool,
    edit_file: Option<(PathBuf, f64, f64)>,
    file_job: Option<thread::JoinHandle<Result<PathBuf, String>>>,
    tray_ok: bool,
    tray_requested: bool,
    login: bool,
    login_prev: bool,
    pending: Option<chrono::DateTime<chrono::Local>>,
    previous: Option<Settings>,
    repeat_at: Option<Instant>,
    photo_count: usize,
    last_file: Option<PathBuf>,
    camera_scan: Option<thread::JoinHandle<Vec<String>>>,
    audio_scan: Option<thread::JoinHandle<Result<audio::Devices, String>>>,
    endpoints: audio::Devices,
    windows: Vec<desktop::Target>,
    monitors: Vec<desktop::Monitor>,
    sort: usize,
    query: String,
    name_edit: Option<String>,
    remove_confirm: bool,
    compact: bool,
    original_size: Vec2,
    exclude_applied: bool,
    bindings: Option<controls::Shortcuts>,
    conflicts: Vec<usize>,
    schedule: [u32; 2],
    devices: Vec<String>,
    pick_at: Option<Instant>,
}
impl App {
    fn new(cc: &eframe::CreationContext<'_>, shot: Option<PathBuf>) -> Self {
        let ctx = &cc.egui_ctx;
        let mut s = Settings::load();
        if shot.is_some() {
            if std::env::args().any(|x| x == "--ui-dark") {
                s.dark_ui = true;
            }
            if std::env::args().any(|x| x == "--ui-light") {
                s.dark_ui = false;
            }
        }
        install_fonts(ctx);
        design_style(ctx, DAY);
        design_style(ctx, NIGHT);
        ctx.set_theme(theme(s.dark_ui));
        let logo = ctx.load_texture(
            "studio-icon",
            egui::ColorImage::from_rgba_unmultiplied([128, 128], &logo_pixels(128)),
            egui::TextureOptions::LINEAR,
        );
        let wallpaper = screen_art(ctx);
        if s.top && shot.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnTop,
            ));
        }
        let time = chrono::Local::now() + chrono::Duration::minutes(5);
        let bindings = shot
            .is_none()
            .then(|| controls::Shortcuts::start(ctx.clone(), s.keys));
        let login = shot.is_none() && shell::login_enabled();
        let mut a = Self {
            wallpaper,
            live: liveview::View::default(),
            preview_requested: false,
            logo,
            advanced: false,
            edit_file: None,
            file_job: None,
            login,
            login_prev: login,
            tray_ok: false,
            tray_requested: shot.is_none() && s.start_tray,
            s,
            page: 3,
            rec: None,
            preview: [None, None],
            display_levels: [0.; 2],
            in_tray: false,
            settings: false,
            tab: 0,
            status: "准备".into(),
            frames: 0,
            shot,
            shot_sent: false,
            files: vec![],
            selected: None,
            library_tab: 0,
            closing: false,
            photo: None,
            preview_bar: false,
            large_preview: false,
            picker: None,
            native_frame: None,
            display_preview: Default::default(),
            title_drag: None,
            after_pick: None,
            parked: false,
            photo_minimized: false,
            show_frame: false,
            frame_drag: None,
            canvas: None,
            menu: None,
            menu_since: 0,
            edge_until: None,
            edge_surface: Default::default(),
            edge_dismissed: false,
            edge_monitor: None,
            free_space: 0,
            pending: None,
            previous: None,
            repeat_at: None,
            photo_count: 0,
            last_file: None,
            camera_scan: None,
            audio_scan: None,
            endpoints: Default::default(),
            windows: vec![],
            monitors: screen_menu::desktop_screens(),
            sort: 0,
            query: String::new(),
            name_edit: None,
            remove_confirm: false,
            compact: false,
            original_size: Vec2::new(860., 650.),
            exclude_applied: false,
            bindings: bindings,
            conflicts: vec![],
            schedule: [
                chrono::Timelike::hour(&time),
                chrono::Timelike::minute(&time),
            ],
            devices: vec![],
            pick_at: None,
        };
        a.refresh();
        if a.shot.is_some() {
            let args: Vec<_> = std::env::args().collect();
            if args.iter().any(|a| a == "--ui-zoom") {
                ctx.set_zoom_factor(1.5);
            }
            if args.iter().any(|a| a == "--ui-mini") {
                a.compact = true;
            }
            if args.iter().any(|a| a == "--ui-bar-menu") {
                a.s.mode = 1;
                ctx.memory_mut(|m| m.open_popup(screen_menu::bar_popup_id()));
            }
            if args.iter().any(|a| a == "--ui-edge") {
                a.preview_bar = true;
                a.s.mode = 1;
                a.s.bar_mode = 1;
                a.s.monitor.clear();
            }
            for pair in args.windows(2) {
                if let Ok(which) = pair[1].parse::<usize>() {
                    if pair[0] == "--ui-menu" && which <= 5 {
                        a.menu = Some(screen_menu::Menu {
                            branch: (1..=4).contains(&which).then_some(which),
                            top: false,
                            at: egui::pos2(20., 113.),
                            windows: Vec::new(),
                            screens: a.monitors.clone(),
                            panels: [None; 2],
                        });
                    }
                    if pair[0] == "--ui-page" && which <= 6 {
                        a.page = which;
                    }
                    if pair[0] == "--ui-panel" && which <= 11 {
                        a.settings = true;
                        a.tab = which;
                        a.advanced = which >= 8;
                    }
                }
            }
        }
        if a.shot.is_none() && a.s.mic && outlook_context() {
            a.status = MIC_HOST_NOTICE.into();
        }
        if a.shot.is_none() && a.s.start_full && !std::env::args().any(|a| a == "--from-login") {
            a.s.mode = 1;
            a.tray_requested = false;
            a.pending =
                Some(chrono::Local::now() + chrono::Duration::seconds(a.s.delay.max(5) as i64));
            a.status = "即将全屏录制，可点击取消定时".into();
        }
        a
    }

    fn locked(&self) -> bool {
        self.rec.is_some() || self.pending.is_some() || self.repeat_at.is_some()
    }
    fn refresh(&mut self) {
        self.files.clear();
        let base = self.s.out_dir();
        let mut folders = vec![base.clone()];
        if self.s.group != 0 {
            for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir())
                    && !entry.file_name().to_string_lossy().starts_with('.')
                {
                    folders.push(entry.path());
                }
            }
        }
        for dir in folders {
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if !matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("mp4" | "avi" | "m4a" | "wav" | "png" | "jpg" | "bmp")
                ) {
                    continue;
                }
                if let Ok(m) = e.metadata() {
                    if m.is_file() {
                        self.files
                            .push((p, m.len(), m.modified().unwrap_or(UNIX_EPOCH)));
                    }
                }
            }
        }
        self.sort_files();
        if !self
            .files
            .iter()
            .any(|(p, _, _)| Some(p) == self.selected.as_ref())
        {
            self.selected = None;
        }
    }
    fn sort_files(&mut self) {
        self.files.sort_by(|a, b| match self.sort {
            1 => a.0.file_name().cmp(&b.0.file_name()),
            2 => b.1.cmp(&a.1),
            _ => b.2.cmp(&a.2),
        });
    }
    fn persist_settings(&mut self) {
        if self.shot.is_none() {
            if let Err(e) = self.s.save() {
                self.status = format!("设置保存失败，{e}");
            }
        }
    }
    fn open_dir(&mut self) {
        let dir = self.s.out_dir();
        if let Err(e) = fs::create_dir_all(&dir) {
            self.status = e.to_string();
        } else {
            open_file(&dir);
        }
    }
    fn choose_folder(&mut self) {
        if let Some(p) = rfd::FileDialog::new().pick_folder() {
            self.s.out = p.display().to_string();
            self.refresh();
        }
    }
    fn navigate(&mut self, page: usize) {
        self.page = page;
        if page == 0 {
            self.refresh();
        }
        if page == 5 {
            self.audio_list();
        }
    }
    fn audio_list(&mut self) {
        if self.audio_scan.is_none() {
            self.audio_scan = Some(thread::spawn(audio::devices));
        }
    }
    fn camera_list(&mut self) {
        if self.camera_scan.is_none() {
            self.camera_scan = Some(thread::spawn(|| {
                let result = cmd()
                    .args([
                        "-hide_banner",
                        "-list_devices",
                        "true",
                        "-f",
                        "dshow",
                        "-i",
                        "dummy",
                    ])
                    .output();
                let Ok(output) = result else {
                    return Vec::new();
                };
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .filter(|l| l.contains("(video)"))
                    .filter_map(|l| l.split('"').nth(1).map(str::to_string))
                    .collect()
            }));
        }
    }
    fn options(&mut self, tab: usize) {
        if self.locked() {
            return;
        }
        if !self.settings {
            self.previous = Some(self.s.clone());
            self.advanced = tab >= 8;
        }
        self.settings = true;
        self.tab = tab;
        if tab == 0 {
            if self.s.mode == 2 {
                self.windows = desktop::windows();
            }
            if self.s.mode == 1 {
                self.monitors = screen_menu::desktop_screens();
            }
        }
        if tab == 2 {
            self.audio_list();
        }
        if tab == 3 || (tab == 0 && self.s.mode == 3) {
            self.camera_list();
        }
    }
    fn apply_settings(&mut self) {
        self.previous = None;
        self.settings = false;
        self.persist_settings();
        self.refresh();
        self.status = "设置已应用".into();
    }
    fn sound_on(&self, i: usize) -> bool {
        if i == 1 && outlook_context() {
            return false;
        }
        self.rec
            .as_ref()
            .map_or([self.s.sound, self.s.mic][i], |r| r.sound_active(i))
    }
    fn stop_preview(&mut self) {
        self.live.stop();
        self.preview = [None, None];
        self.display_levels = [0.; 2];
    }

    fn update_meters(&mut self, ctx: &egui::Context) {
        if self.shot.is_some()
            || self.closing
            || self.in_tray
            || self.picker.is_some()
            || self.tray_requested
            || self.photo_minimized
            || ctx.input(|i| i.viewport().minimized == Some(true))
        {
            self.stop_preview();
            return;
        }
        let dt = ctx.input(|i| i.stable_dt);
        for i in 0..2 {
            let mic = i == 1;
            if !self.sound_on(i) {
                self.preview[i] = None;
                self.display_levels[i] = 0.;
                continue;
            }
            let peak = if let Some(rec) = &self.rec {
                if rec.phase != Phase::Recording {
                    self.display_levels[i] = 0.;
                    continue;
                }
                rec.level(i)
            } else {
                let pid = if mic {
                    None
                } else if let Ok(pid) = self.s.audio_process() {
                    pid
                } else {
                    // A missing selected window must never become desktop loopback.
                    self.preview[i] = None;
                    self.display_levels[i] = 0.;
                    continue;
                };
                let endpoint = &self.s.endpoints[i];
                if self.preview[i]
                    .as_ref()
                    .is_some_and(|p| p.pid != pid || p.device != *endpoint)
                {
                    self.preview[i] = None;
                    self.display_levels[i] = 0.;
                }
                let preview = self.preview[i]
                    .get_or_insert_with(|| audio::Preview::start(mic, endpoint, pid));
                if let Some(error) = preview.take_error() {
                    self.status = error;
                }
                preview.peak() * self.s.volumes[i] as f32 / 100.
            };
            self.display_levels[i] = if mic && self.s.mic_gated() {
                0.
            } else {
                meter_level(self.display_levels[i], peak, dt)
            };
        }
        if self.preview.iter().any(Option::is_some) {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn sound_action(&mut self, i: usize) {
        if i == 1 && outlook_context() {
            self.status = MIC_HOST_NOTICE.into();
            return;
        }
        if let Some(r) = &self.rec {
            let mask = 1 << i;
            if r.enabled.load(Ordering::Relaxed) & mask == 0 {
                if r.phase == Phase::Recording {
                    r.join_source(i);
                    self.status = "正在开启声源…".into();
                } else {
                    self.status = "请在录制中开启声源".into();
                }
                return;
            }
            let was = r.muted.fetch_xor(mask, Ordering::Relaxed);
            self.status = format!(
                "{}{}",
                if i == 0 { "系统声音" } else { "麦克风" },
                if was & mask == 0 {
                    "已静音"
                } else {
                    "已恢复"
                }
            );
        } else if !self.locked() {
            if i == 0 {
                self.s.sound = !self.s.sound;
            } else {
                self.s.mic = !self.s.mic;
            }
            if !self.sound_on(i) {
                self.preview[i] = None;
                self.display_levels[i] = 0.;
            }
        }
    }
    fn start_now(&mut self, ctx: &egui::Context) {
        self.stop_preview();
        self.display_preview.before_capture();
        self.pending = None;
        let avoid = self.s.mode == 0 && !self.s.follows() && selection_ui::overlaps(self.s.rect);
        if avoid || self.s.minimize {
            self.parked = true;
            if self.s.mode == 0 && !self.s.follows() {
                self.show_frame = true;
            }
            selection_ui::minimize();
            selection_ui::flush();
        }
        self.free_space = disk_free(&self.s.out_dir());
        self.monitors = screen_menu::desktop_screens();
        match Recorder::start(self.s.clone(), false) {
            Ok(r) => {
                self.rec = Some(r);
                self.previous = None;
                self.settings = false;
                self.status = "正在启动…".into();
                self.persist_settings();
                if self.s.beep {
                    controls::shutter();
                }
            }
            Err(e) => {
                self.status = e;
                if self.parked {
                    self.return_to_main(ctx);
                }
            }
        }
    }
    fn toggle(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.rec.as_mut() {
            r.action(Action::Stop);
            self.status = "正在保存…".into();
            return;
        }
        if self.pending.take().is_some() {
            self.status = "已取消等待录制".into();
            if self.parked {
                self.return_to_main(ctx);
            }
            return;
        }
        if self.picker.is_some() || self.pick_at.is_some() {
            self.status = "请先完成目标选择".into();
            return;
        }
        if !self.prepare_target(ctx, Some(Intent::Record)) {
            return;
        }
        if let Err(e) = self.s.validate(false) {
            if self.parked {
                self.return_to_main(ctx);
            }
            self.status = e;
            if self.s.out.trim().is_empty() {
                self.options(9);
            } else if self.s.mode == 4 {
                self.navigate(5);
            } else if self.s.logo && !Path::new(&self.s.logo_path).is_file() {
                self.options(6);
            } else if self.s.overlay() && self.s.camera.is_empty() {
                self.options(3);
            } else {
                self.options(0);
            }
            return;
        }
        if self.s.delay > 0 {
            self.pending =
                Some(chrono::Local::now() + chrono::Duration::seconds(self.s.delay as i64));
            self.status = "倒计时中，按 Esc 或录制键取消".into();
        } else {
            self.start_now(ctx);
        }
    }
    fn pause(&mut self) {
        if let Some(r) = self.rec.as_mut() {
            r.action(if r.phase == Phase::Paused {
                Action::Resume
            } else {
                Action::Pause
            });
            self.status = r.phase.label().into();
        }
    }
    fn photo_action(&mut self, ctx: &egui::Context) {
        if self.repeat_at.take().is_some() {
            self.status = format!("已停止连续截图，共 {} 张", self.photo_count);
            if self.photo_minimized && self.photo.is_none() && self.rec.is_none() {
                self.photo_minimized = false;
                self.return_to_main(ctx);
            }
            self.refresh();
            return;
        }
        if self.picker.is_some() || self.pick_at.is_some() || self.photo.is_some() {
            return;
        }
        if !self.prepare_target(ctx, Some(Intent::Snapshot)) {
            return;
        }
        if let Err(e) = self.s.validate(true) {
            self.status = e;
            if self.parked && self.rec.is_none() {
                self.return_to_main(ctx);
            }
            if !self.locked() {
                if self.s.photo_logo && !Path::new(&self.s.logo_path).is_file() {
                    self.options(6);
                } else if self.s.out.trim().is_empty() {
                    self.options(9);
                } else if self.s.mode != 4 {
                    self.options(0);
                }
            }
            return;
        }
        self.photo_count = 0;
        if self.rec.is_none()
            && self.pending.is_none()
            && !self.exclude_applied
            && self.s.mode <= 1
            && desktop::click_area(&self.s).is_some_and(selection_ui::overlaps)
        {
            self.photo_minimized = true;
            selection_ui::minimize();
            selection_ui::flush();
        }
        if self.s.repeat {
            self.repeat_at = Some(Instant::now());
        }
        self.persist_settings();
        self.capture_image();
    }
    fn capture_image(&mut self) {
        if self.s.mode == 3 {
            self.live.stop();
        }
        self.display_preview.before_capture();
        let settings = self.s.clone();
        if self.repeat_at.is_some() {
            self.repeat_at = Some(Instant::now() + Duration::from_millis(settings.interval_ms));
        }
        self.photo = Some(thread::spawn(move || media::screenshot(settings)));
    }
    fn poll(&mut self, ctx: &egui::Context) {
        if self
            .file_job
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.file_job.take().unwrap().join() {
                Ok(Ok(file)) => {
                    self.status = format!("已导出 {}", file.display());
                    self.last_file = Some(file);
                    self.refresh();
                }
                Ok(Err(e)) => {
                    self.status = format!("导出失败，{e}");
                    self.closing = false;
                }
                _ => self.status = "导出任务已中断".into(),
            }
        }
        if self
            .camera_scan
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            self.devices = self.camera_scan.take().unwrap().join().unwrap_or_default();
            if self.devices.is_empty() {
                self.status = "未找到可用摄像头".into();
            }
        }
        if self
            .audio_scan
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.audio_scan.take().unwrap().join() {
                Ok(Ok(list)) => self.endpoints = list,
                Ok(Err(e)) => self.status = e,
                _ => self.status = "设备读取失败".into(),
            }
        }
        if self.rec.is_some() && self.frames % 60 == 0 {
            self.free_space = disk_free(&self.s.out_dir());
        }
        if self.rec.as_mut().is_some_and(|r| r.update()) {
            let r = self.rec.as_ref().unwrap();
            self.status = format!("{}    {}", r.phase.label(), r.info);
        }
        if self.rec.as_ref().is_some_and(Recorder::done) {
            let result = self.rec.take().unwrap().join();
            self.canvas = None;
            if !self.closing && (self.parked || self.s.minimize) {
                self.return_to_main(ctx);
            }
            if self.s.beep {
                controls::shutter();
            }
            match result {
                Ok(saved) => {
                    self.show_frame = false;
                    self.native_frame = None;
                    let file = saved.path.file_name().unwrap().to_string_lossy();
                    self.status = if let Some(warning) = saved.warning {
                        self.closing = false;
                        if warning.contains("未录入麦克风") {
                            format!("已保存，{warning} · {file}")
                        } else {
                            format!("已保存 {file}。{warning}")
                        }
                    } else {
                        if self.s.mode == 4 {
                            "录音已保存".into()
                        } else {
                            "录制已保存".into()
                        }
                    };
                    self.refresh();
                    self.last_file = Some(saved.path);
                }
                Err(e) => {
                    self.closing = false;
                    self.status = e;
                }
            }
        }
        if self
            .photo
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.photo.take().unwrap().join() {
                Ok(Ok(file)) => {
                    self.photo_count += 1;
                    self.last_file = Some(file);
                    if self.s.shutter {
                        controls::shutter();
                    }
                    self.status = if self.repeat_at.is_some() {
                        format!("连续截图中，已保存 {} 张", self.photo_count)
                    } else {
                        "截图已保存".into()
                    };
                    if self.repeat_at.is_none() || self.page == 0 {
                        self.refresh();
                    }
                }
                Ok(Err(e)) => {
                    self.status = format!("截图失败，{e}");
                    self.repeat_at = None;
                }
                _ => {
                    self.status = "截图线程异常退出".into();
                    self.repeat_at = None;
                }
            }
        }
        if self.photo_minimized && self.repeat_at.is_none() && self.photo.is_none() {
            self.photo_minimized = false;
            if self.rec.is_none() && !self.closing {
                self.return_to_main(ctx);
            }
        }
        if self.closing {
            if self.rec.is_none() && self.photo.is_none() && self.file_job.is_none() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        if self.picker.is_none()
            && self.menu.is_none()
            && !self.large_preview
            && !ctx.memory(|m| m.is_popup_open(screen_menu::bar_popup_id()))
            && !self.settings
            && self.canvas.is_none()
            && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            if self.pending.is_some() {
                self.toggle(ctx);
            } else if self.repeat_at.is_some() {
                self.photo_action(ctx);
            }
        }
        if self.pending.is_some_and(|t| chrono::Local::now() >= t) {
            self.start_now(ctx);
        }
        if let Some(id) = self
            .s
            .window_id
            .filter(|_| self.s.mode == 2 && self.frames % 12 == 0)
        {
            if let Some(t) = desktop::window(id.hwnd).filter(|w| w.id == id) {
                self.s.window = t.title;
            }
        }
        if self.photo.is_none() && self.repeat_at.is_some_and(|t| Instant::now() >= t) {
            self.capture_image();
        }
        if self.pick_at.is_some_and(|at| Instant::now() >= at) {
            self.pick_at = None;
            let t = desktop::window(unsafe { GetForegroundWindow() });
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            if let Some(t) = t {
                self.set_window(&t, None);
            } else {
                self.status = "请切换到要录制的应用窗口".into();
            }
        }
        if self.shot.is_none()
            && self.s.capture_hide != self.exclude_applied
            && ctx.input(|i| i.focused)
        {
            if controls::exclude(self.s.capture_hide) {
                self.exclude_applied = self.s.capture_hide;
            } else {
                self.s.capture_hide = self.exclude_applied;
                self.status = "系统未能应用窗口排除设置".into();
            }
        }
        if self.shot.is_none() && !self.settings {
            if let Some(keys) = &mut self.bindings {
                keys.sync(self.s.keys);
            }
        }
        while let Some(action) = self.bindings.as_ref().and_then(|b| b.rx.try_recv().ok()) {
            match action {
                controls::Event::Tray(ok) => self.tray_ok = ok,
                controls::Event::Restore => {
                    self.in_tray = false;
                    self.tray_requested = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                controls::Event::Conflict(list) => {
                    let had_conflicts = !self.conflicts.is_empty();
                    self.conflicts = list;
                    if had_conflicts && self.conflicts.is_empty() && self.rec.is_none() {
                        self.status = "快捷键已恢复".into();
                    }
                    if !self.conflicts.is_empty() {
                        self.status = format!(
                            "{} 被其他程序占用。释放后自动恢复，点击此处改键",
                            self.conflicts
                                .iter()
                                .map(|&i| self.s.keys[i].label())
                                .collect::<Vec<_>>()
                                .join("、")
                        );
                    }
                }
                controls::Event::Run(i) if !self.settings && self.picker.is_none() => match i {
                    0 => self.toggle(ctx),
                    1 => self.pause(),
                    2 => self.photo_action(ctx),
                    3 | 4 => self.sound_action(i - 3),
                    5 if !self.locked() => self.begin_pick(ctx, picker::Pick::Area),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    fn close(&mut self, ctx: &egui::Context) {
        self.repeat_at = None;
        self.pending = None;
        if self.rec.is_some() || self.photo.is_some() || self.file_job.is_some() {
            self.closing = true;
            if self.rec.is_some() {
                self.toggle(ctx);
            }
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn heading(ui: &mut egui::Ui, t: &str) {
        ui.label(ui_copy(t).font(semibold(20.)).color(surface(ui).text));
    }
    fn recording_text(&self) -> &'static str {
        if self.pending.is_some() {
            "取消定时"
        } else {
            match self.rec.as_ref().map(|r| r.phase) {
                None if self.needs_window() => "选窗录制",
                None => "开始录制",
                Some(Phase::Saving) => "正在保存",
                Some(Phase::Starting) => "取消录制",
                _ => "结束录制",
            }
        }
    }
    fn time_label(&self) -> String {
        if let Some(at) = self.pending {
            format_time(((at - chrono::Local::now()).num_milliseconds().max(0) as u64 + 999) / 1000)
        } else {
            format_time(self.rec.as_ref().map_or(0, Recorder::seconds))
        }
    }
    fn needs_window(&self) -> bool {
        self.s.mode == 2
            && self.rec.is_none()
            && (self.s.window.is_empty()
                || self
                    .s
                    .window_id
                    .is_some_and(|id| desktop::client_rect(id).is_none()))
    }
    fn state_label(&self) -> String {
        if self.needs_window() {
            return "等待选择窗口".into();
        }
        if let Some(at) = self.pending {
            return format!("定时  {}", at.format("%H:%M:%S"));
        }
        if self.repeat_at.is_some() && self.rec.is_none() {
            return format!("连续截图  {} 张", self.photo_count);
        }
        self.rec
            .as_ref()
            .map_or("准备就绪", |r| r.phase.label())
            .to_string()
    }

    fn set_compact(&mut self, ctx: &egui::Context) {
        self.live.stop();
        self.large_preview = false;
        self.edge_surface.hide();
        self.display_preview.clear();
        self.native_frame = None;
        use egui::ViewportCommand as Cmd;
        self.compact = !self.compact;
        if self.compact {
            self.original_size = ctx.screen_rect().size();
            ctx.send_viewport_cmd(Cmd::Maximized(false));
            ctx.send_viewport_cmd(Cmd::MinInnerSize(Vec2::new(540., 66.)));
            ctx.send_viewport_cmd(Cmd::InnerSize(Vec2::new(590., 66.)));
        } else {
            ctx.send_viewport_cmd(Cmd::MinInnerSize(Vec2::new(860., 650.)));
            ctx.send_viewport_cmd(Cmd::InnerSize(self.original_size));
        }
        ctx.send_viewport_cmd(Cmd::WindowLevel(if self.s.top || self.compact {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }));
    }

    fn short_target(&self) -> String {
        if self.s.mode != 1 {
            return self.s.target();
        }
        let label = if self.s.monitor == "*" {
            "全部显示器".to_owned()
        } else {
            self.monitors
                .iter()
                .position(|d| {
                    if self.s.monitor.is_empty() {
                        d.primary
                    } else {
                        d.name == self.s.monitor
                    }
                })
                .map(|i| format!("显示器 {}", i + 1))
                .unwrap_or_else(|| "主显示器".into())
        };
        match desktop::screen(&self.s.monitor) {
            Ok([_, _, w, h]) => format!("{label}   ·   {w} × {h}"),
            Err(e) => e,
        }
    }
    fn state_color(&self, pal: Palette) -> Color32 {
        if self.pending.is_some()
            || self.needs_window()
            || self.rec.as_ref().is_some_and(|r| r.phase == Phase::Paused)
        {
            pal.alert
        } else if self.rec.is_some() || self.repeat_at.is_some() {
            pal.danger
        } else {
            pal.positive
        }
    }
    fn meter(&self, ui: &egui::Ui, r: egui::Rect, i: usize) {
        let pal = surface(ui);
        let active = self.sound_on(i);
        let level = self.display_levels[i];
        let count = (r.width() / 6.).floor().clamp(6., 16.) as usize;
        let step = r.width() / count as f32;
        for n in 0..count {
            let hot = active && (n as f32) < level * count as f32;
            let color = if hot {
                if n + 1 == count {
                    pal.danger
                } else if n + 2 >= count {
                    pal.alert
                } else {
                    pal.positive
                }
            } else if active {
                if pal.dark {
                    rgb(0x44566f)
                } else {
                    rgb(0xc8d7eb)
                }
            } else {
                pal.line
            };
            ui.painter().rect_filled(
                egui::Rect::from_min_size(
                    r.min + Vec2::new(n as f32 * step, 0.),
                    Vec2::new(step - 1.8, r.height()),
                ),
                1.,
                color,
            );
        }
    }

    fn command_tools(&mut self, ui: &mut egui::Ui, row: egui::Rect, mini: bool) {
        let pal = surface(ui);
        let p = ui.painter().clone();
        let paused = self.rec.as_ref().is_some_and(|r| r.phase == Phase::Paused);
        let can_pause = self
            .rec
            .as_ref()
            .is_some_and(|r| matches!(r.phase, Phase::Paused | Phase::Recording));
        let saving = self.rec.as_ref().is_some_and(|r| r.phase == Phase::Saving);
        let compact = row.width() < 194.;
        let side = if compact { 31. } else { 36. };
        let pbox = middle(row, row.left(), side, 36.);
        let pause_label = if paused {
            "继续录制"
        } else {
            "暂停录制"
        };
        let pause = hit(ui, pbox, egui::Id::new("pause"), pause_label, can_pause)
            .tool_hint(format!("{pause_label}    {}", self.s.keys[1].label()));
        if pause.hovered() && can_pause {
            p.rect_filled(pbox, 7., pal.hover);
        }
        glyph(
            ui,
            pbox,
            if paused { 16 } else { 9 },
            17.,
            if can_pause { pal.text } else { pal.control },
        );
        outline(ui, pbox, &pause);
        if can_pause && pause.clicked() {
            self.pause();
        }
        let shot = middle(row, row.right() - side, side, 36.);
        let gap = if compact { 4. } else { 8. };
        let rec = egui::Rect::from_min_max(
            egui::pos2(pbox.right() + gap, row.center().y - 20.),
            egui::pos2(shot.left() - gap, row.center().y + 20.),
        );
        let label = self.recording_text();
        let res = hit(ui, rec, egui::Id::new("begin"), label, !saving)
            .tool_hint(format!("{label}    {}", self.s.keys[0].label()));
        let red = if saving {
            pal.muted
        } else if res.is_pointer_button_down_on() {
            rgb(0xa51631)
        } else if res.hovered() {
            rgb(0xbd1835)
        } else {
            RECORD
        };
        p.rect_filled(rec, 9., red);
        let show_text = rec.width() > 90.;
        let width = if show_text {
            text_width(&p, label, semibold(14.))
        } else {
            0.
        };
        let mark = rec.center() - Vec2::new(if show_text { (width + 10.) / 2. } else { 0. }, 0.);
        if saving {
            let spinner = egui::Rect::from_center_size(mark, Vec2::splat(15.));
            ui.put(spinner, egui::Spinner::new().size(14.).color(WHITE));
        } else if self.rec.is_some() || self.pending.is_some() {
            p.rect_filled(
                egui::Rect::from_center_size(mark, Vec2::splat(11.)),
                2.,
                WHITE,
            );
        } else {
            p.circle_stroke(mark, 7.8, Stroke::new(1.4_f32, WHITE));
            p.circle_filled(mark, 4.4, WHITE);
        }
        if show_text {
            title_mid(&p, mark + Vec2::new(16., 0.), label, 14., WHITE);
        }
        outline(ui, rec, &res);
        if res.clicked() && !saving {
            self.toggle(ui.ctx());
        }
        let repeating = self.repeat_at.is_some();
        let caption = if repeating {
            "停止连续截图"
        } else {
            "截图"
        };
        let res = hit(ui, shot, egui::Id::new("image"), caption, true)
            .tool_hint(format!("{caption}    {}", self.s.keys[2].label()));
        if res.hovered() || repeating {
            p.rect_filled(shot, 7., if repeating { pal.selected } else { pal.hover });
        }
        if self.photo.is_some() && !repeating {
            ui.put(
                shot.shrink(7.),
                egui::Spinner::new().size(17.).color(pal.accent),
            );
        } else {
            glyph(
                ui,
                shot,
                if repeating { 29 } else { 8 },
                if mini { 18. } else { 19. },
                if repeating { pal.danger } else { pal.text },
            );
        }
        outline(ui, shot, &res);
        if res.clicked() {
            self.photo_action(ui.ctx());
        }
    }
    fn inputs(&mut self, ui: &mut egui::Ui, row: egui::Rect, short: bool) {
        let pal = surface(ui);
        let p = ui.painter().clone();
        let count = if short { 2 } else { 5 };
        let step = row.width() / count as f32;
        let locked = self.locked();
        for n in 0..count {
            let j = if short { n } else { [2, 0, 1, 3, 4][n] };
            let caption = ["系统声音", "麦克风", "摄像头画中画", "鼠标效果", "文字水印"][j];
            let enabled = if j < 2 {
                self.sound_on(j)
            } else {
                match j {
                    2 => self.s.overlay(),
                    3 => self.s.clicks || self.s.cursor_glow,
                    _ => self.s.caption_on,
                }
            };
            let kind = match (j, enabled) {
                (0, false) => 37,
                (1, false) => 38,
                (0, true) => 15,
                (1, true) => 5,
                (2, _) => 41,
                (3, _) => 13,
                _ => 18,
            };
            let active = !locked || j < 2;
            let unit = middle(
                row,
                row.left() + step * n as f32 + (step - 36.).max(0.) * 0.5,
                step.min(36.),
                36.,
            );
            let tip = if j == 1 && outlook_context() {
                MIC_HOST_NOTICE.to_owned()
            } else if j < 2 {
                format!(
                    "{}{}{}",
                    if enabled { "关闭" } else { "开启" },
                    caption,
                    if !locked && !short {
                        "   ·   右键设置"
                    } else {
                        ""
                    }
                )
            } else {
                caption.to_owned()
            };
            let button =
                hit(ui, unit, egui::Id::new(("top_tool", j)), caption, active).tool_hint(tip);
            if enabled || button.hovered() {
                p.rect_filled(
                    unit.shrink(1.),
                    7.,
                    if enabled { pal.selected } else { pal.hover },
                );
            }
            let color = if enabled {
                pal.accent
            } else if !active {
                pal.control
            } else {
                pal.muted
            };
            glyph(ui, unit, kind, if j == 4 { 17. } else { 18. }, color);
            if j < 2 && enabled {
                let level = self.display_levels[j];
                for k in 0..8 {
                    let col = if enabled && (k as f32) < level * 8. {
                        pal.positive
                    } else {
                        pal.border
                    };
                    p.rect_filled(
                        egui::Rect::from_min_size(
                            unit.right_center()
                                + Vec2::new(if step < 43. { -3. } else { 1. }, 9.5 - k as f32 * 3.),
                            Vec2::new(3., 2.),
                        ),
                        0.6,
                        col,
                    );
                }
            }
            outline(ui, unit, &button);
            if j < 2 && button.clicked() {
                self.sound_action(j);
            }
            if (button.secondary_clicked() || button.clicked() && j >= 2) && !locked && !short {
                self.options([2, 2, 3, 4, 7][j]);
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, mini: bool) {
        let pal = surface(ui);
        let area = ui.max_rect();
        let p = ui.painter().clone();
        if mini {
            let edge = window_stroke(ui.ctx(), pal);
            p.rect(area.shrink(edge.width * 0.5), 11., pal.card, edge);
            let right = area.right() - 10.;
            let restore = middle(area, right - 34., 34., 36.);
            let commands = middle(area, restore.left() - 211., 202., 46.);
            let sound = middle(area, commands.left() - 98., 84., 42.);
            let drag =
                egui::Rect::from_min_max(area.min, egui::pos2(sound.left() - 8., area.bottom()));
            let response = ui
                .interact(drag, egui::Id::new("drag_mini"), Sense::click_and_drag())
                .on_hover_cursor(egui::CursorIcon::Grab);
            title_drag::handle(&mut self.title_drag, &response, true);
            let left = drag.left() + 22.;
            p.circle_filled(
                egui::pos2(left, drag.center().y - 9.),
                4.,
                self.state_color(pal),
            );
            paint_label(
                &p,
                egui::pos2(left + 13., drag.center().y - 10.),
                Align2::LEFT_CENTER,
                &self.time_label(),
                FontId::monospace(21.),
                pal.text,
            );
            let detail = if self.rec.is_some() || self.pending.is_some() {
                self.state_label()
            } else {
                self.short_target()
            };
            let s = fit_text(&p, &detail, FontId::proportional(12.), drag.width() - 32.);
            label_mid(
                &p,
                egui::pos2(left - 4., drag.center().y + 13.),
                &s,
                12.,
                pal.muted,
            );
            self.inputs(ui, sound, true);
            rule(&p, area, commands.left() - 6., 24., pal.line);
            self.command_tools(ui, commands, true);
            if icon_button(ui, restore, "expand_bar", 47, "返回完整窗口") {
                self.set_compact(ui.ctx());
            }
            return;
        }
        let row = egui::Rect::from_min_size(area.min, Vec2::new(area.width(), 66.));
        let w = row.width();
        let tiny = w < 690.;
        let pad = if w < 805. { 12. } else { 20. };
        let start = row.left() + pad;
        // Grow the control groups gradually between the minimum and full layout.
        let room = ((w - 860.) / 84.).clamp(0., 1.);
        let gap = 8. + (6. * room).round();
        let actions_w = if tiny {
            166.
        } else {
            198. + (8. * room).round()
        };
        let commands = middle(row, row.right() - pad - actions_w, actions_w, 44.);
        let inputs_w = if tiny {
            78.
        } else {
            200. + 5. * (4. * room).round()
        };
        let sources = middle(row, commands.left() - inputs_w - 2. * gap, inputs_w, 44.);
        let limit = sources.left() - gap;
        let mode = middle(row, start, 108. + (22. * room).round(), 40.);
        let title = if self.s.follows() {
            "追随"
        } else {
            ["矩形", "全屏", "窗口", "屏幕", "屏幕"][self.s.mode]
        };
        let res = hit(
            ui,
            mode,
            egui::Id::new("desktop_modes"),
            "选择屏幕录制模式",
            true,
        )
        .tool_hint("选择屏幕录制模式");
        let expanded = self.menu.as_ref().is_some_and(|m| !m.top);
        let active = self.s.mode < 3;
        let mode_color = if active || expanded {
            pal.accent
        } else {
            pal.text
        };
        p.rect(
            mode,
            8.,
            if active || expanded {
                pal.selected
            } else if res.hovered() {
                pal.hover
            } else {
                pal.field
            },
            Stroke::new(
                1_f32,
                if expanded || res.hovered() {
                    pal.accent
                } else if active {
                    if pal.dark {
                        rgb(0x406796)
                    } else {
                        rgb(0xb9d7fa)
                    }
                } else {
                    pal.border
                },
            ),
        );
        let cut = mode.right() - 32.;
        let left = egui::pos2((start + cut) * 0.5, mode.center().y);
        glyph(
            ui,
            middle(mode, left.x - 27., 19., 18.),
            if self.s.follows() {
                13
            } else {
                [0, 0, 22, 0, 0][self.s.mode]
            },
            18.,
            mode_color,
        );
        title_mid(&p, left + Vec2::new(1., 0.), title, 14., mode_color);
        rule(
            &p,
            mode,
            cut,
            19.,
            if pal.dark {
                rgb(0x46607e)
            } else {
                rgb(0xb2cce9)
            },
        );
        glyph(
            ui,
            middle(mode, cut, 32., 24.),
            if expanded { 20 } else { 32 },
            11.,
            mode_color,
        );
        outline(ui, mode, &res);
        if res.clicked() || res.secondary_clicked() {
            self.open_modes(false, None);
        }
        let space = limit - mode.right() - 2. * gap;
        if self.rec.is_some() || self.pending.is_some() {
            let time = self.time_label();
            let storage = if self.pending.is_some() {
                self.state_label()
            } else {
                let used = self
                    .rec
                    .as_ref()
                    .map_or(0, |r| r.size.load(Ordering::Relaxed));
                format!(
                    "{}  /  {} 可用",
                    storage_size(used),
                    storage_size(self.free_space)
                )
            };
            let left = mode.right() + gap;
            if space > 132. {
                paint_label(
                    &p,
                    egui::pos2(left + 4., row.center().y - 9.),
                    Align2::LEFT_CENTER,
                    &time,
                    FontId::monospace(22.),
                    pal.text,
                );
                label_mid(
                    &p,
                    egui::pos2(left + 4., row.center().y + 12.),
                    &fit_text(&p, &storage, FontId::proportional(12.), space - 10.),
                    12.,
                    pal.muted,
                );
            }
        } else if space > 94. {
            let slots = mode_slots(row, mode.right() + gap, space);
            let locked = self.locked();
            for (n, (i, t, k)) in [
                (0, "框选", 14),
                (2, "窗口", 22),
                (3, "设备", 17),
                (4, "仅音频", 5),
            ]
            .into_iter()
            .enumerate()
            {
                let r = slots[n];
                let help = match i {
                    0 => format!("隐藏主窗口并框选区域    {}", self.s.keys[5].label()),
                    2 => "在桌面上点选一个窗口".into(),
                    3 => "选择摄像头或采集设备".into(),
                    _ => "仅录制音频".into(),
                };
                let button = hit(ui, r, egui::Id::new(("mode", i)), t, !locked).tool_hint(help);
                let selected = self.s.mode == i && !(i == 0 && self.s.follows());
                if button.hovered() || selected {
                    p.rect_filled(r, 7., if selected { pal.selected } else { pal.hover });
                }
                let color = if selected {
                    pal.accent
                } else if locked {
                    pal.control
                } else {
                    pal.text
                };
                let content = 25. + text_width(&p, t, FontId::proportional(13.5));
                if r.width() < content + 6. {
                    glyph(ui, r, k, 18., color);
                } else {
                    let x = r.center().x - content * 0.5;
                    glyph(ui, middle(r, x, 18., 18.), k, 17., color);
                    label_mid(&p, egui::pos2(x + 25., r.center().y), t, 13.5, color);
                }
                outline(ui, r, &button);
                if button.clicked() && !locked {
                    self.choose_target(ui.ctx(), i);
                }
            }
        }
        rule(&p, row, limit, 26., pal.border);
        self.inputs(ui, sources, tiny);
        rule(&p, row, commands.left() - gap, 26., pal.border);
        self.command_tools(ui, commands, false);
        self.target_line(ui, egui::Rect::from_min_max(row.left_bottom(), area.max));
    }

    fn target_line(&mut self, ui: &mut egui::Ui, row: egui::Rect) {
        let pal = surface(ui);
        let p = ui.painter().clone();
        let y = row.center().y;
        let pad = if row.width() < 805. { 12. } else { 20. };
        p.rect_filled(row, 0., pal.title);
        for line_y in [row.top(), row.bottom() - 0.5] {
            p.hline(row.x_range(), line_y, Stroke::new(1_f32, pal.line));
        }
        let right = row.right() - pad;
        let collapse = middle(row, right - 30., 30., 30.);
        if icon_button(ui, collapse, "collapse", 20, "切换到迷你控制条") {
            self.set_compact(ui.ctx());
        }
        let timer = middle(row, collapse.left() - 98., 86., 30.);
        paint_label(
            &p,
            timer.center(),
            Align2::CENTER_CENTER,
            &self.time_label(),
            FontId::monospace(17.),
            pal.text,
        );
        let state = self.state_label();
        let status_width = text_width(&p, &state, FontId::proportional(13.)).ceil() + 16.;
        let status = middle(row, timer.left() - status_width - 12., status_width, 28.);
        let color = self.state_color(pal);
        p.circle_filled(egui::pos2(status.left() + 4., y), 3.6, color);
        label_mid(
            &p,
            status.left_center() + Vec2::new(15., 0.),
            &state,
            13.,
            color,
        );
        let mut end = status.left() - 18.;
        rule(&p, row, end, 18., pal.border);
        end -= 12.;
        if row.width() >= 760. {
            let files = middle(row, end - 102., 102., 32.);
            for (i, (kind, tip)) in [(17, "视频文件"), (4, "图像文件"), (59, "音频文件")]
                .into_iter()
                .enumerate()
            {
                let r = middle(row, files.left() + 34. * i as f32, 32., 30.);
                if icon_button(ui, r, &format!("open_group_{i}"), kind, tip) {
                    self.library_tab = i;
                    self.selected = None;
                    self.query.clear();
                    self.navigate(0);
                }
            }
            end = files.left() - 10.;
            rule(&p, row, end, 18., pal.border);
            end -= 12.;
        }
        let frame =
            self.s.mode == 0 && !self.s.follows() || self.s.mode == 2 && self.s.window_id.is_some();
        if self.s.mode == 1 || frame {
            let text = if frame {
                if self.show_frame {
                    "隐藏控制条"
                } else {
                    "显示控制条"
                }
            } else {
                ["控制栏 · 自动", "控制栏 · 固定", "控制栏 · 隐藏"][self.s.bar_mode]
            };
            let width = if row.width() < 625. {
                34.
            } else {
                if frame {
                    99.
                } else {
                    118.
                }
            };
            let b = middle(row, end - width, width, 29.);
            let res = hit(ui, b, egui::Id::new("control_options"), text, true);
            if frame {
                if res.clicked() {
                    self.show_frame = !self.show_frame;
                    if !self.show_frame {
                        self.native_frame = None;
                    }
                }
            } else if let Some(next) = screen_menu::bar_menu(ui, &res, self.s.bar_mode) {
                self.set_bar_mode(next);
            }
            let expanded = !frame && ui.memory(|m| m.is_popup_open(screen_menu::bar_popup_id()));
            if expanded || res.hovered() {
                p.rect_filled(b, 6., if expanded { pal.selected } else { pal.hover });
            }
            if width > 60. {
                paint_label(
                    &p,
                    b.center() - Vec2::new(if frame { 0. } else { 8. }, 0.),
                    Align2::CENTER_CENTER,
                    text,
                    FontId::proportional(13.),
                    if expanded || res.hovered() {
                        pal.accent
                    } else {
                        pal.text
                    },
                );
                if !frame {
                    glyph(
                        ui,
                        middle(row, b.right() - 23., 16., 18.),
                        if expanded { 20 } else { 32 },
                        10.,
                        if expanded { pal.accent } else { pal.muted },
                    );
                }
            } else {
                glyph(ui, b, 25, 16., pal.muted);
            }
            outline(ui, b, &res);
            if width <= 60. && !expanded {
                res.tool_hint(text);
            }
            end = b.left() - 10.;
        }
        let left = row.left() + pad + 2.;
        let source = middle(row, left, (end - left).max(10.), 30.);
        let detail = self.target_desc();
        let target = hit(
            ui,
            source,
            egui::Id::new("target_desc"),
            "选择录制目标",
            true,
        )
        .tool_hint(&detail);
        if target.clicked() {
            self.open_modes(false, None);
        }
        glyph(
            ui,
            middle(row, left, 18., 18.),
            [14, 0, 22, 17, 5][self.s.mode],
            16.,
            pal.muted,
        );
        // Reserve the display name and resolution before spending space on coordinates.
        let x = left + 26.;
        let available = end - x;
        let font = FontId::proportional(13.);
        let short = self.short_target();
        let dense = detail.replace("   ·   ", "  ·  ").replace(", ", ",");
        let (shown, sz) = if text_width(&p, &detail, font.clone()) <= available {
            (detail, 13.)
        } else if text_width(&p, &dense, FontId::proportional(12.5)) <= available {
            (dense, 12.5)
        } else {
            (fit_text(&p, &short, font, available), 13.)
        };
        label_mid(
            &p,
            egui::pos2(x, y),
            &shown,
            sz,
            if target.hovered() {
                pal.accent
            } else {
                pal.text
            },
        );
        outline(ui, source, &target);
    }

    fn update_view(&mut self, ctx: &egui::Context) {
        let editing = self.settings
            && (self.tab == 3 && self.s.overlay() || self.tab == 0 && self.s.mode == 3);
        let home = self.page == 3 && !self.settings;
        let visible = (home || editing)
            && self.s.live_preview
            && self.s.mode != 4
            && !self.compact
            && !self.closing
            && !self.parked
            && !self.in_tray
            && !self.tray_requested
            && !self.photo_minimized
            && self.picker.is_none()
            && self.pick_at.is_none()
            && !ctx.input(|i| i.viewport().minimized == Some(true));
        if !visible || self.shot.is_some() {
            return;
        }
        self.preview_requested = true;
        let camera_available = !outlook_context()
            && !(self.s.mode == 3 && (self.photo.is_some() || self.repeat_at.is_some()))
            && (!editing
                || self.devices.contains(&self.s.camera)
                || self
                    .previous
                    .as_ref()
                    .is_some_and(|p| p.camera == self.s.camera));
        self.live
            .update(ctx, &self.s, self.rec.as_ref(), camera_available);
    }

    fn monitor(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        let r = draw_monitor(ui, area, &self.wallpaper, &self.s);
        if self.s.mode == 4 {
            return;
        }
        if !self.settings && (ui.is_rect_visible(r) || self.large_preview) {
            self.update_view(ui.ctx());
        }
        let pip = if self.s.live_preview {
            self.live.paint(ui, r, &self.s)
        } else {
            let p = ui.painter();
            p.rect_filled(r, 4., Color32::from_black_alpha(115));
            paint_label(
                p,
                r.center(),
                Align2::CENTER_CENTER,
                if self.locked() {
                    "预览已关闭"
                } else {
                    "点击开启预览"
                },
                FontId::proportional(12.),
                WHITE,
            );
            None
        };
        let idle = !self.locked();
        let on_pip = idle && pip.is_some_and(|inset| ui.rect_contains_pointer(inset));
        let camera = idle
            && self.s.mode == 3
            && (self.s.camera.is_empty() || self.live.webcam.error.is_some());
        let window = idle
            && self.s.mode == 2
            && (self.s.window_id.is_none() || self.live.primary.error.is_some());
        let hint = if !self.s.live_preview {
            "开启实时预览"
        } else if on_pip || camera {
            "选择或更换摄像头"
        } else if window {
            "选择要预览的窗口"
        } else if idle {
            "单击放大预览 · 右键关闭预览"
        } else {
            "放大预览"
        };
        let res = hit(
            ui,
            r,
            egui::Id::new("home_preview"),
            hint,
            self.s.live_preview || idle,
        )
        .tool_hint(hint);
        outline(ui, r, &res);
        if idle && (res.secondary_clicked() || res.clicked() && !self.s.live_preview) {
            self.s.live_preview = !self.s.live_preview;
            if !self.s.live_preview {
                self.live.stop();
                self.large_preview = false;
            }
            self.persist_settings();
        } else if res.clicked() {
            if on_pip || camera {
                self.live.stop();
                self.options(if camera { 0 } else { 3 });
            } else if window {
                self.begin_pick(ui.ctx(), picker::Pick::Window);
            } else {
                self.large_preview = true;
            }
        }
    }

    fn preview_window(&mut self, ctx: &egui::Context) {
        if !self.large_preview {
            return;
        }
        let mut open = true;
        let w = (ctx.screen_rect().width() - 100.)
            .min((ctx.screen_rect().height() - 140.) * 16. / 9.)
            .min(720.);
        egui::Window::new("实时预览")
            .id(egui::Id::new("live_view"))
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .fade_in(false)
            .fade_out(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::new(w, w * 9. / 16.), Sense::hover());
                self.live.paint(ui, r, &self.s);
                ui.horizontal(|ui| {
                    if self.s.overlay() && self.s.own_camera {
                        ui.label(ui_copy("摄像头将单独保存"));
                    }
                    if !self.locked() && ui.button(ui_copy("关闭实时预览")).clicked() {
                        self.s.live_preview = false;
                        self.live.stop();
                        self.persist_settings();
                    }
                });
            });
        self.large_preview =
            open && self.s.live_preview && !ctx.input(|i| i.key_pressed(egui::Key::Escape));
    }

    fn home(&mut self, ui: &mut egui::Ui) {
        let pal = surface(ui);
        let p = ui.painter().clone();
        let width = ui.available_width();
        let (tabs, _) = ui.allocate_exact_size(Vec2::new(width, 40.), Sense::hover());
        let compact = width < 480.;
        p.hline(
            tabs.x_range(),
            tabs.bottom() - 1.,
            Stroke::new(1_f32, pal.border),
        );
        let cell = if compact { (width / 6.).min(58.) } else { 68. };
        for (n, label) in ["开始", "视频", "图像", "音频"].into_iter().enumerate() {
            let active = if self.page == 3 {
                n == 0
            } else {
                self.library_tab + 1 == n
            };
            let r = middle(tabs, tabs.left() + cell * n as f32, cell, 38.);
            let res = hit(ui, r, egui::Id::new(("home_tab", n)), label, true);
            if res.hovered() && !active {
                p.rect_filled(r.shrink2(Vec2::new(2., 4.)), 6., pal.hover);
            }
            paint_label(
                &p,
                r.center() - Vec2::new(0., 3.),
                Align2::CENTER_CENTER,
                label,
                if active {
                    semibold(15.)
                } else {
                    FontId::proportional(14.5)
                },
                if active { pal.accent } else { pal.muted },
            );
            if active {
                p.rect_filled(
                    egui::Rect::from_center_size(
                        r.center_bottom() - Vec2::new(0., 1.),
                        Vec2::new(36., 3.),
                    ),
                    1.5,
                    pal.accent,
                );
            }
            outline(ui, r, &res);
            if res.clicked() {
                if n == 0 {
                    self.page = 3;
                } else {
                    self.library_tab = n - 1;
                    self.selected = None;
                    self.query.clear();
                    self.navigate(0);
                }
            }
        }
        let open = middle(
            tabs,
            tabs.right() - if compact { 38. } else { 122. },
            if compact { 38. } else { 122. },
            30.,
        )
        .translate(Vec2::new(0., -4.));
        if if compact {
            icon_button(ui, open, "home_dir", 40, "打开文件夹")
        } else {
            action_button(ui, open, "home_dir", "打开文件夹", Some(40), true)
        } {
            self.open_dir();
        }
        if self.page == 0 {
            self.library(ui);
            return;
        }
        let (source, _) = ui.allocate_exact_size(
            Vec2::new(width, if compact { 156. } else { 161. }),
            Sense::hover(),
        );
        surface_rect(&p, source, pal);
        let gap = if compact { 16. } else { 22. };
        let left = source.left() + gap;
        let art_width = if width >= 575. {
            (width * 0.33).min(248.)
        } else {
            0.
        };
        let text_end = source.right() - art_width - gap;
        if art_width > 0. {
            let area = egui::Rect::from_min_max(
                egui::pos2(source.right() - art_width - 6., source.top() + 6.),
                source.right_bottom() - Vec2::new(12., 6.),
            );
            self.monitor(ui, area);
        }
        let top = source.top();
        let title = if self.s.follows() {
            "追随鼠标"
        } else {
            [
                "区域录制",
                "全屏录制",
                "窗口录制",
                "摄像头录制",
                "仅录制音频",
            ][self.s.mode]
        };
        title_mid(&p, egui::pos2(left, top + 36.), title, 22., pal.text);
        let desc = self.short_target();
        let caption = fit_text(&p, &desc, FontId::proportional(14.), text_end - left);
        label_mid(&p, egui::pos2(left, top + 70.), &caption, 14., pal.muted);
        ui.interact(
            egui::Rect::from_min_size(egui::pos2(left, top + 54.), Vec2::new(text_end - left, 30.)),
            egui::Id::new("target_caption"),
            Sense::hover(),
        )
        .tool_hint(desc);
        let current = match self.s.mode {
            0 if self.s.follows() => "跟随尺寸",
            0 => "重新框选",
            1 => "选择显示器",
            2 if self.s.window_id.is_some() => "重选窗口",
            2 => "点选窗口",
            3 => "选择设备",
            _ => "选择声源",
        };
        let locked = self.locked();
        let y = source.bottom() - 40.;
        let row = egui::Rect::from_center_size(egui::pos2(left, y), Vec2::new(1., 34.));
        let show_icons = text_end - left >= 358.;
        let mut x = left;
        for (i, (title, kind)) in [
            (current, [14, 0, 22, 17, 5][self.s.mode]),
            ("定时录制", 19),
            ("格式设置", 1),
        ]
        .into_iter()
        .enumerate()
        {
            let w = if show_icons {
                [118., 106., 106.][i]
            } else {
                [96., 84., 84.][i]
            };
            let r = middle(row, x, w, 34.);
            if action_button(
                ui,
                r,
                &format!("home_{i}"),
                title,
                show_icons.then_some(kind),
                !locked,
            ) {
                if i == 0 && self.s.follows() {
                    self.open_modes(false, Some(4));
                } else if i == 0 && self.s.mode == 1 {
                    self.open_modes(false, Some(2));
                } else if i == 0 {
                    self.choose_target(ui.ctx(), self.s.mode);
                } else {
                    self.options(if i == 1 { 10 } else { 1 });
                }
            }
            x += w + 10.;
        }
        let stack = width < 546.;
        let (surface, _) = ui.allocate_exact_size(
            Vec2::new(width, if stack { 367. } else { 184. }),
            Sense::hover(),
        );
        surface_rect(&p, surface, pal);
        if stack {
            p.hline(
                surface.left() + gap..=surface.right() - gap,
                surface.center().y,
                Stroke::new(1_f32, pal.line),
            );
        } else {
            rule(
                &p,
                surface,
                surface.center().x,
                surface.height() - 36.,
                pal.line,
            );
        }
        for k in 0..2 {
            let pane = if stack {
                egui::Rect::from_min_size(
                    surface.min + Vec2::new(0., 184. * k as f32),
                    Vec2::new(width, 183.),
                )
            } else {
                egui::Rect::from_min_size(
                    surface.min + Vec2::new(width * 0.5 * k as f32, 0.),
                    Vec2::new(width * 0.5, 178.),
                )
            };
            let x = pane.left() + gap;
            let end = pane.right() - gap;
            let header = pane.top() + 26.;
            title_mid(
                &p,
                egui::pos2(x, header),
                if k == 0 {
                    "声音与鼠标"
                } else {
                    "录制格式"
                },
                15.5,
                pal.text,
            );
            let tool = egui::Rect::from_center_size(egui::pos2(end - 8., header), Vec2::splat(28.));
            if icon_button(
                ui,
                tool,
                if k == 0 {
                    "sound_config"
                } else {
                    "video_config"
                },
                1,
                if k == 0 {
                    "声音设置"
                } else {
                    "格式设置"
                },
            ) {
                self.options(if k == 0 { 2 } else { 1 });
            }
            for i in 0..3 {
                let line = egui::Rect::from_center_size(
                    egui::pos2(pane.center().x, pane.top() + 65. + i as f32 * 40.),
                    Vec2::new(pane.width(), 36.),
                );
                let kind = if k == 0 {
                    [15, 5, 13][i]
                } else {
                    [17, 49, 59][i]
                };
                let name = if k == 0 {
                    ["系统声音", "麦克风", "鼠标指针"][i]
                } else {
                    ["画面", "编码", "音频"][i]
                };
                glyph(ui, middle(line, x, 18., 18.), kind, 16.5, pal.muted);
                label_mid(
                    &p,
                    egui::pos2(x + 28., line.center().y),
                    name,
                    13.5,
                    pal.text,
                );
                if k == 0 {
                    let mut value = if i < 2 {
                        self.sound_on(i)
                    } else {
                        self.s.cursor
                    };
                    if i < 2 {
                        let width = ((end - x) - 165.).min(116.);
                        if width >= 30. {
                            self.meter(ui, middle(line, end - 58. - width, width, 9.), i);
                        }
                    }
                    let prev = value;
                    switch(
                        ui,
                        middle(line, end - 39., 39., 21.),
                        &format!("sound_{i}"),
                        name,
                        &mut value,
                        !self.locked() || i < 2 && self.rec.is_some(),
                    );
                    if value != prev {
                        if i == 2 {
                            self.s.cursor = value;
                        } else {
                            self.sound_action(i);
                        }
                    }
                } else {
                    let value = match i {
                        0 if self.s.mode == 4 => "仅音频".into(),
                        0 => format!("{}   ·   {} fps", self.s.video_size(), self.s.fps),
                        1 if self.s.mode == 4 => "M4A".into(),
                        1 => format!("H.264   ·   {}   ·   Q{}", self.s.format, self.s.quality),
                        _ if self.sound_on(0) || self.sound_on(1) => {
                            format!("AAC   ·   {} kbps", self.s.bitrate)
                        }
                        _ => "已关闭".into(),
                    };
                    let value = fit_text(&p, &value, FontId::proportional(13.5), end - x - 78.);
                    paint_label(
                        &p,
                        egui::pos2(end, line.center().y),
                        Align2::RIGHT_CENTER,
                        &value,
                        FontId::proportional(13.5),
                        pal.muted,
                    );
                }
            }
        }
    }

    fn titlebar(&mut self, ctx: &egui::Context, pal: Palette) {
        egui::TopBottomPanel::top("top")
            .exact_height(46.)
            .frame(egui::Frame::none().fill(pal.title))
            .show(ctx, |ui| {
                let r = ui.max_rect();
                let p = ui.painter().clone();
                let max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                let logo = middle(r, r.left() + 20., 25., 25.);
                p.image(
                    self.logo.id(),
                    logo,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                    WHITE,
                );
                title_mid(
                    &p,
                    egui::pos2(logo.right() + 10., r.center().y),
                    "Screen Studio",
                    16.,
                    pal.text,
                );
                let mut right = r.right();
                for (kind, id, tip) in [
                    (10, "close", "关闭"),
                    (
                        if max { 33 } else { 12 },
                        "maximize",
                        if max { "还原" } else { "最大化" },
                    ),
                    (11, "minimize", "最小化"),
                ] {
                    right -= 45.;
                    let b = middle(r, right, 45., r.height());
                    let res = hit(ui, b, egui::Id::new(id), tip, true).tool_hint(tip);
                    let danger = res.hovered() && kind == 10;
                    if res.hovered() {
                        p.rect_filled(b, 0., if danger { RECORD } else { pal.hover });
                    }
                    glyph(ui, b, kind, 11., if danger { WHITE } else { pal.text });
                    if res.has_focus() {
                        p.rect_stroke(b.shrink(3.), 3., Stroke::new(1.5_f32, pal.accent));
                    }
                    if res.clicked() {
                        match kind {
                            10 => self.close(ctx),
                            11 => {
                                self.stop_preview();
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                            }
                            _ => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!max)),
                        }
                    }
                }
                right -= 11.;
                rule(&p, r, right, 18., pal.border);
                right -= 11.;
                for (kind, id, tip) in [
                    (21, "tray", "最小化到托盘"),
                    (7, "folder", "打开输出文件夹"),
                    (19, "clock", "定时录制"),
                    (
                        if pal.dark { 36 } else { 35 },
                        "theme",
                        if pal.dark {
                            "切换为浅色"
                        } else {
                            "切换为深色"
                        },
                    ),
                ] {
                    right -= 42.;
                    if icon_button(ui, middle(r, right + 4., 34., 32.), id, kind, tip) {
                        match kind {
                            21 => {
                                if self.tray_ok && self.rec.is_none() && self.pending.is_none() {
                                    self.tray_requested = true;
                                } else {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                                }
                            }
                            19 => self.options(10),
                            35 | 36 => {
                                if !self.settings {
                                    self.s.dark_ui = !self.s.dark_ui;
                                    ctx.set_theme(theme(self.s.dark_ui));
                                    self.persist_settings();
                                    ctx.request_repaint();
                                }
                            }
                            _ => self.open_dir(),
                        }
                    }
                }
                let drag_r = r.with_max_x(right);
                let drag = ui.interact(
                    drag_r,
                    egui::Id::new("window_drag"),
                    Sense::click_and_drag(),
                );
                title_drag::handle(&mut self.title_drag, &drag, false);
                if drag.double_clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
                }
                p.hline(r.x_range(), r.bottom() - 0.45, Stroke::new(1_f32, pal.line));
            });
    }
    fn footer(&mut self, ctx: &egui::Context, pal: Palette) {
        egui::TopBottomPanel::bottom("status")
            .exact_height(44.)
            .frame(egui::Frame::none().fill(pal.title))
            .show(ctx, |ui| {
                let row = ui.max_rect();
                let p = ui.painter().clone();
                p.hline(row.x_range(), row.top() + 0.5, Stroke::new(1_f32, pal.line));
                let warning = self.status.contains("被其他程序占用")
                    || [
                        "失败",
                        "错误",
                        "中断",
                        "无法",
                        "不可用",
                        "超时",
                        "请先",
                        "未录入麦克风",
                        "访问被拒绝",
                    ]
                    .iter()
                    .any(|t| self.status.contains(t));
                let show_status = warning || self.status != "准备" && self.s.tips;
                let file = self.last_file.as_ref().filter(|f| f.exists()).cloned();
                let path = file.as_ref().map_or_else(|| self.s.out_dir(), Clone::clone);
                let label = if file.is_some() {
                    "最近保存"
                } else {
                    "保存至"
                };
                let directory = path
                    .parent()
                    .and_then(|folder| folder.file_name())
                    .unwrap_or_default()
                    .to_string_lossy();
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let full = path.display().to_string();
                let mut start = row.left() + 20.;
                if show_status {
                    let color = if warning {
                        pal.alert
                    } else if self.rec.is_some() {
                        pal.danger
                    } else {
                        pal.muted
                    };
                    let max = (row.width() * 0.63).min(600.);
                    let message = fit_text(&p, &self.status, FontId::proportional(13.), max - 25.);
                    let r = middle(
                        row,
                        start,
                        text_width(&p, &message, FontId::proportional(13.)) + 26.,
                        31.,
                    );
                    glyph(
                        ui,
                        middle(row, start, 16., 18.),
                        if warning { 42 } else { 6 },
                        14.,
                        color,
                    );
                    label_mid(
                        &p,
                        egui::pos2(start + 23., row.center().y),
                        &message,
                        13.,
                        color,
                    );
                    let locate = self.status.contains(MIC_HOST_NOTICE);
                    let clickable = locate
                        || self.status.contains("被其他程序占用")
                            && !self.locked()
                            && !self.settings;
                    let tip = if locate {
                        format!("{}\n点击定位程序", self.status)
                    } else {
                        self.status.clone()
                    };
                    let res = hit(ui, r, egui::Id::new("full_status"), &self.status, clickable)
                        .on_hover_text(tip);
                    if clickable && res.clicked() {
                        if locate {
                            open_file(app_dir());
                        } else {
                            self.options(11);
                        }
                    }
                    start = r.right() + 14.;
                    rule(&p, row, start, 15., pal.border);
                    start += 14.;
                }
                let mut end = row.right() - 18.;
                if let Some(parent) = file
                    .as_deref()
                    .and_then(Path::parent)
                    .filter(|_| row.width() > 640.)
                {
                    let locate = middle(row, end - 91., 91., 28.);
                    if action_button(ui, locate, "recent_folder", "所在目录", Some(40), true) {
                        open_file(parent);
                    }
                    end -= 101.;
                }
                let folder = middle(row, start, (end - start).max(10.), 30.);
                let res =
                    hit(ui, folder, egui::Id::new("footer_path"), label, true).on_hover_text(&full);
                glyph(
                    ui,
                    middle(row, start, 16., 18.),
                    if file.is_some() { 44 } else { 7 },
                    15.,
                    pal.muted,
                );
                let mut x = start + 28.;
                let font = FontId::proportional(13.5);
                let y = row.center().y;
                let label_width = text_width(&p, label, font.clone()).ceil();
                if end - x >= label_width + 125. {
                    label_mid(&p, egui::pos2(x, y), label, 13.5, pal.muted);
                    x += label_width + 16.;
                }
                let width = end - x - 24.;
                let mut caption = if file.is_none() && !show_status {
                    full.clone()
                } else {
                    name.to_string()
                };
                if file.is_none() && text_width(&p, &caption, font.clone()) > width {
                    caption = format!(r"…\{directory}\{name}");
                    if text_width(&p, &caption, font.clone()) > width {
                        caption = name.to_string();
                    }
                }
                let display = fit_text(&p, &caption, font, width);
                label_mid(
                    &p,
                    egui::pos2(x, y),
                    &display,
                    13.5,
                    if res.hovered() { pal.accent } else { pal.text },
                );
                glyph(ui, middle(row, end - 14., 14., 16.), 39, 11., pal.muted);
                outline(ui, folder, &res);
                if res.clicked() {
                    if file.is_some() {
                        open_file(&path);
                    } else {
                        self.open_dir();
                    }
                }
            });
    }
    fn sidebar(&mut self, ctx: &egui::Context, pal: Palette) {
        let slim = ctx.screen_rect().width() < 810.;
        let width = if slim { 65. } else { 164. };
        egui::SidePanel::left("nav")
            .exact_width(width)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::none().fill(pal.panel))
            .show(ctx, |ui| {
                if self.settings {
                    ui.disable();
                }
                let r = ui.max_rect();
                let p = ui.painter().clone();
                p.vline(r.right() - 0.5, r.y_range(), Stroke::new(1_f32, pal.line));
                let step = ((r.height() - 78.) / 6.).clamp(26., 47.);
                let h = step - 4.;
                for (n, (i, name, kind)) in [
                    (3, "首页", 3),
                    (1, "常规", 31),
                    (2, "录像", 17),
                    (4, "截图", 8),
                    (5, "音频", 5),
                    (6, "关于", 6),
                ]
                .into_iter()
                .enumerate()
                {
                    let b = egui::Rect::from_min_size(
                        r.min + Vec2::new(12., 16. + step * n as f32),
                        Vec2::new(r.width() - 24., h),
                    );
                    let res = hit(ui, b, egui::Id::new(("nav", i)), name, true);
                    let active = self.page == i || self.page == 0 && i == 3;
                    if active || res.hovered() {
                        p.rect_filled(b, 8., if active { pal.selected } else { pal.hover });
                    }
                    let c = if active { pal.accent } else { pal.text };
                    glyph(
                        ui,
                        if slim {
                            b
                        } else {
                            middle(b, b.left() + 13., 20., 20.)
                        },
                        kind,
                        17.,
                        if active { pal.accent } else { pal.muted },
                    );
                    if !slim {
                        let pos = b.left_center() + Vec2::new(46., 0.);
                        if active {
                            title_mid(&p, pos, name, 14., c);
                        } else {
                            label_mid(&p, pos, name, 14., c);
                        }
                    }
                    outline(ui, b, &res);
                    if res.clicked() {
                        self.navigate(i);
                    }
                    if slim {
                        res.on_hover_text(name);
                    }
                }
                let show_keys = !slim && r.height() >= 438.;
                let y = if show_keys {
                    r.bottom() - 142.
                } else {
                    r.bottom() - 43.
                };
                p.hline(
                    r.left() + 19. ..=r.right() - 19.,
                    y - 7.,
                    Stroke::new(1_f32, pal.border),
                );
                let b = egui::Rect::from_min_size(
                    egui::pos2(r.left() + 12., y),
                    Vec2::new(r.width() - 24., 34.),
                );
                let label = if self.conflicts.is_empty() {
                    "快捷键"
                } else {
                    "热键冲突"
                };
                let res = hit(ui, b, egui::Id::new("key_settings"), label, !self.locked())
                    .on_hover_text("自定义快捷键");
                if res.hovered() {
                    p.rect_filled(b, 6., pal.hover);
                }
                let key_color = if self.conflicts.is_empty() {
                    pal.muted
                } else {
                    pal.alert
                };
                glyph(
                    ui,
                    if slim {
                        b
                    } else {
                        middle(b, b.left() + 8., 18., 18.)
                    },
                    34,
                    16.,
                    key_color,
                );
                if !slim {
                    title_mid(
                        &p,
                        b.left_center() + Vec2::new(34., 0.),
                        label,
                        13.,
                        key_color,
                    );
                    glyph(ui, middle(b, b.right() - 23., 16., 16.), 39, 11., key_color);
                }
                outline(ui, b, &res);
                if res.clicked() && !self.locked() {
                    self.options(11);
                }
                if show_keys {
                    for i in 0..3 {
                        let yc = y + 50. + i as f32 * 30.;
                        label_mid(
                            &p,
                            egui::pos2(r.left() + 22., yc),
                            ["录制", "暂停", "截图"][i],
                            12.5,
                            pal.muted,
                        );
                        let col = if self.conflicts.contains(&i) {
                            pal.danger
                        } else {
                            pal.text
                        };
                        let full = self.s.keys[i].label().replace("+", " + ");
                        let font = FontId::proportional(12.5);
                        let text = if text_width(&p, &full, font.clone()) > 77. {
                            self.s.keys[i].label()
                        } else {
                            full.clone()
                        };
                        let text = fit_text(&p, &text, font.clone(), 77.);
                        let tw = (text_width(&p, &text, font.clone()) + 14.).max(38.);
                        let key = egui::Rect::from_center_size(
                            egui::pos2(r.right() - 20. - tw / 2., yc),
                            Vec2::new(tw, 22.),
                        );
                        p.rect(key, 4., pal.card, Stroke::new(1_f32, pal.border));
                        paint_label(&p, key.center(), Align2::CENTER_CENTER, &text, font, col);
                        ui.interact(key, egui::Id::new(("key_hint", i)), Sense::hover())
                            .on_hover_text(full);
                    }
                }
            });
    }

    fn library(&mut self, ui: &mut egui::Ui) {
        let pal = surface(ui);
        ui.horizontal_wrapped(|ui| {
            let w = (ui.available_width() - 342.).clamp(130., 405.);
            ui.add_sized(
                [w, 32.],
                egui::TextEdit::singleline(&mut self.query)
                    .desired_width(w - 10.)
                    .hint_text("搜索文件名")
                    .vertical_align(egui::Align::Center),
            );
            choice(
                ui,
                "sort",
                &mut self.sort,
                &["按日期排序", "按名称排序", "按大小排序"],
            );
            if ui.button(ui_copy("刷新")).clicked() {
                self.refresh();
            }
            if ui
                .add_enabled(!self.locked(), egui::Button::new(ui_copy("更改目录")))
                .clicked()
            {
                self.choose_folder();
            }
        });
        let mut open = false;
        let query = self.query.to_lowercase();
        let mut count = 0;
        let mut bytes = 0;
        section(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("file_list")
                .max_height((ui.ctx().screen_rect().height() - 430.).clamp(175., 420.))
                .min_scrolled_height(155.)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (p, size, modified) in &self.files {
                        let kind = match p.extension().and_then(|v| v.to_str()) {
                            Some("mp4" | "avi") => 0,
                            Some("jpg" | "png" | "bmp") => 1,
                            _ => 2,
                        };
                        let name = p.file_name().unwrap().to_string_lossy();
                        if kind != self.library_tab || !name.to_lowercase().contains(&query) {
                            continue;
                        }
                        count += 1;
                        bytes += size;
                        let (r, res) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 37.),
                            Sense::click(),
                        );
                        if self.selected.as_ref() == Some(p) || res.hovered() {
                            ui.painter().rect_filled(
                                r,
                                5.,
                                if self.selected.as_ref() == Some(p) {
                                    surface(ui).selected
                                } else {
                                    surface(ui).border
                                },
                            );
                        }
                        let painter = ui.painter();
                        let display =
                            fit_text(painter, &name, FontId::proportional(13.5), r.width() - 236.);
                        label_mid(
                            painter,
                            r.left_center() + Vec2::new(10., 0.),
                            &display,
                            13.5,
                            surface(ui).text,
                        );
                        paint_label(
                            painter,
                            r.right_center() - Vec2::new(106., 0.),
                            Align2::RIGHT_CENTER,
                            &chrono::DateTime::<chrono::Local>::from(*modified)
                                .format("%m-%d  %H:%M")
                                .to_string(),
                            FontId::proportional(12.5),
                            surface(ui).muted,
                        );
                        paint_label(
                            painter,
                            r.right_center() - Vec2::new(10., 0.),
                            Align2::RIGHT_CENTER,
                            &format!("{:.2} MB", *size as f64 / 1048576.),
                            FontId::proportional(12.5),
                            surface(ui).muted,
                        );
                        if res.clicked() {
                            self.selected = Some(p.clone());
                            self.name_edit = None;
                            self.remove_confirm = false;
                        }
                        if res.double_clicked() {
                            open = true;
                        }
                        res.on_hover_text(p.display().to_string());
                    }
                    if count == 0 {
                        let (r, _) = ui.allocate_exact_size(
                            Vec2::new(
                                ui.available_width(),
                                ui.available_height().clamp(130., 350.),
                            ),
                            Sense::hover(),
                        );
                        let point = r.center();
                        let k = self.library_tab;
                        let what = ["视频", "截图", "音频"][k];
                        let symbol = egui::Rect::from_center_size(
                            point - Vec2::new(0., 35.),
                            Vec2::splat(46.),
                        );
                        ui.painter().rect_filled(symbol, 12., pal.selected);
                        glyph(ui, symbol, [17, 4, 59][k], 22., pal.accent);
                        let label = if query.is_empty() {
                            format!("还没有{what}")
                        } else {
                            "没有匹配的文件".into()
                        };
                        let hint = if query.is_empty() {
                            [
                                "录制完成后，可以在这里播放和剪辑视频。",
                                "点击顶部相机即可保存截图。",
                                "仅录制音频或另存音轨后，文件会显示在这里。",
                            ][k]
                        } else {
                            "试试其他文件名，或清空搜索框。"
                        };
                        paint_label(
                            ui.painter(),
                            point + Vec2::new(0., 8.),
                            Align2::CENTER_CENTER,
                            &label,
                            semibold(15.),
                            pal.text,
                        );
                        paint_label(
                            ui.painter(),
                            point + Vec2::new(0., 36.),
                            Align2::CENTER_CENTER,
                            hint,
                            FontId::proportional(13.),
                            pal.muted,
                        );
                    }
                });
        });
        ui.horizontal_wrapped(|ui| {
            let file = self.selected.clone().filter(|p| {
                p.is_file()
                    && p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&query)
            });
            ui.spacing_mut().button_padding.x = 8.;
            ui.add_enabled_ui(file.is_some(), |ui| {
                ui.spacing_mut().item_spacing.x = 7.;
                if ui.button(ui_copy("播放 / 查看")).clicked() {
                    open = true;
                }
                if let Some(path) = file.as_ref() {
                    if open {
                        open_file(path);
                    }
                    if self.library_tab != 1
                        && ui
                            .add_enabled(
                                self.file_job.is_none(),
                                egui::Button::new(ui_copy("剪辑")),
                            )
                            .clicked()
                    {
                        self.edit_file = Some((path.clone(), 0., 30.));
                        self.name_edit = None;
                        self.remove_confirm = false;
                    }
                    if ui.button(ui_copy("重命名")).clicked() {
                        self.edit_file = None;
                        self.name_edit =
                            Some(path.file_stem().unwrap().to_string_lossy().into_owned());
                        self.remove_confirm = false;
                    }
                    if ui
                        .add_enabled(self.file_job.is_none(), egui::Button::new(ui_copy("导出")))
                        .on_hover_text("复制到文件夹或本机同步盘")
                        .clicked()
                    {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            let src = path.clone();
                            let dest = dir.join(path.file_name().unwrap());
                            self.status = "正在导出文件…".into();
                            self.file_job = Some(thread::spawn(move || {
                                let mut input = fs::File::open(src).map_err(|e| e.to_string())?;
                                let mut output =
                                    fs::File::create_new(&dest).map_err(|e| e.to_string())?;
                                std::io::copy(&mut input, &mut output)
                                    .map_err(|e| e.to_string())?;
                                Ok(dest)
                            }));
                        }
                    }
                    if ui.button(ui_copy("定位")).clicked() {
                        let _ = Command::new("explorer.exe")
                            .arg("/select,")
                            .arg(path)
                            .spawn();
                    }
                    if ui.button(ui_copy("复制路径")).clicked() {
                        ui.ctx().copy_text(path.display().to_string());
                        self.status = "路径已复制".into();
                    }
                    if ui.button(ui_copy("删除").color(pal.danger)).clicked() {
                        self.edit_file = None;
                        self.remove_confirm = true;
                        self.name_edit = None;
                    }
                } else {
                    for l in ["剪辑", "重命名", "导出", "定位", "复制路径", "删除"] {
                        let _ = ui.button(l);
                    }
                }
            });
            note(
                ui,
                format!(" {count} 项  ·  {:.1} MB", bytes as f64 / 1048576.),
            );
        });
        if let Some(path) = self.selected.clone() {
            if let Some((file, mut start, mut duration)) = self.edit_file.take() {
                if file == path {
                    ui.horizontal(|ui| {
                        ui.label(ui_copy("起点"));
                        ui.add(
                            egui::DragValue::new(&mut start)
                                .range(0.0..=86400.0)
                                .speed(0.1)
                                .suffix(" 秒"),
                        );
                        ui.label(ui_copy("时长"));
                        ui.add(
                            egui::DragValue::new(&mut duration)
                                .range(0.1..=86400.0)
                                .speed(0.1)
                                .suffix(" 秒"),
                        );
                        if ui.button(ui_copy("导出片段")).clicked() {
                            self.status = "正在剪辑，保留原文件…".into();
                            self.file_job = Some(thread::spawn(move || {
                                let is_audio = matches!(
                                    file.extension().and_then(|v| v.to_str()),
                                    Some("wav" | "m4a")
                                );
                                let ext = if is_audio { "m4a" } else { "mp4" };
                                let dest = file.with_file_name(format!("Clip {}.{ext}", stamp()));
                                let mut c = cmd();
                                c.args([
                                    "-n",
                                    "-v",
                                    "error",
                                    "-abort_on",
                                    "empty_output",
                                    "-ss",
                                    &start.to_string(),
                                    "-i",
                                ])
                                .arg(&file)
                                .args(["-t", &duration.to_string()]);
                                if is_audio {
                                    c.arg("-vn");
                                } else {
                                    c.args([
                                        "-c:v", "libx264", "-preset", "veryfast", "-crf", "18",
                                    ]);
                                }
                                media::run(
                                    c.args(["-c:a", "aac", "-movflags", "+faststart"])
                                        .arg(&dest),
                                )?;
                                Ok(dest)
                            }));
                        } else if !ui.button(ui_copy("取消")).clicked() {
                            self.edit_file = Some((file, start, duration));
                        }
                    });
                }
            }
            if let Some(mut name) = self.name_edit.take() {
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut name);
                    if ui.button(ui_copy("保存名称")).clicked() {
                        let dest = path.with_file_name(format!(
                            "{}.{}",
                            safe_stem(&name),
                            path.extension().unwrap().to_string_lossy()
                        ));
                        if dest.exists() {
                            self.status = "文件名已存在".into();
                            self.name_edit = Some(name);
                        } else if let Err(e) = fs::rename(&path, &dest) {
                            self.status = e.to_string();
                        } else {
                            self.selected = Some(dest);
                            self.refresh();
                            self.status = "名称已更新".into();
                        }
                    } else if !ui.button(ui_copy("取消")).clicked() {
                        self.name_edit = Some(name);
                    }
                });
            }
            if self.remove_confirm {
                ui.horizontal(|ui| {
                    ui.label(ui_copy("删除选中的文件？"));
                    if ui.button(ui_copy("确认删除")).clicked() {
                        self.status = match recycle(&path) {
                            Ok(()) => "已删除选中文件".into(),
                            Err(e) => e,
                        };
                        self.remove_confirm = false;
                        self.refresh();
                    }
                    if ui.button(ui_copy("取消")).clicked() {
                        self.remove_confirm = false;
                    }
                });
            }
        }
    }

    fn output_settings(&mut self, ui: &mut egui::Ui) {
        self.folder_row(ui);
        form(ui, "自动建子目录", |ui| {
            choice(
                ui,
                "folders",
                &mut self.s.group,
                &["关闭", "按录制目标", "按媒体类型", "按日期"],
            );
            tick(ui, &mut self.s.cache, "启用写入缓冲");
        });
        form(ui, "文件名称", |ui| {
            choice(
                ui,
                "naming",
                &mut self.s.naming,
                &[
                    "类型 + 日期时间",
                    "目标 + 日期时间",
                    "前缀 + 日期时间",
                    "仅日期时间",
                ],
            );
            if self.s.naming == 2 {
                ui.add(egui::TextEdit::singleline(&mut self.s.prefix).desired_width(145.));
            }
        });
        let k = if self.s.mode == 4 { 2 } else { 0 };
        note(
            ui,
            format!(
                "示例   {}",
                self.s
                    .directory(k)
                    .join(
                        self.s.filename(
                            k,
                            &chrono::Local::now()
                                .format("%Y-%m-%d %H-%M-%S-%3f")
                                .to_string(),
                            self.s.extension()
                        )
                    )
                    .display()
            ),
        );
    }
    fn target_settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for (i, label) in MODES.iter().enumerate() {
                if ui.selectable_value(&mut self.s.mode, i, *label).changed() {
                    self.options(0);
                }
            }
        });
        ui.separator();
        match self.s.mode {
            0 => {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.s.following, false, ui_copy("固定矩形"));
                    ui.radio_value(&mut self.s.following, true, ui_copy("追随鼠标"));
                });
                if self.s.following {
                    ui.horizontal(|ui| {
                        ui.label(ui_copy("跟随尺寸"));
                        ui.add(
                            egui::DragValue::new(&mut self.s.follow_size[0])
                                .range(8..=16384)
                                .prefix("宽 "),
                        );
                        ui.add(
                            egui::DragValue::new(&mut self.s.follow_size[1])
                                .range(8..=16384)
                                .prefix("高 "),
                        );
                    });
                    note(ui, "鼠标位于画面中心，到达桌面边缘时停止平移。");
                    return;
                }
                if ui.button(ui_copy("在屏幕上拖动框选")).clicked() {
                    self.begin_pick(ui.ctx(), picker::Pick::Area);
                }
                ui.horizontal_wrapped(|ui| {
                    for (w, h) in AREA_SIZES {
                        if ui.button(format!("{w} × {h}")).clicked() {
                            let world = desktop::screen("*").unwrap_or(self.s.rect);
                            self.s.rect = picker::preset(
                                [w, h],
                                desktop::mouse_pos().unwrap_or([0, 0]),
                                &self.monitors,
                                world,
                            );
                        }
                    }
                });
                ui.horizontal(|ui| {
                    for (i, t) in ["X", "Y", "宽", "高"].into_iter().enumerate() {
                        ui.label(t);
                        ui.add(egui::DragValue::new(&mut self.s.rect[i]).range(if i < 2 {
                            -32000..=32000
                        } else {
                            2..=32000
                        }));
                    }
                });
                note(ui, "尺寸和坐标使用屏幕的物理像素。");
            }
            1 => {
                for (index, monitor) in self.monitors.iter().enumerate() {
                    let [x, y, w, h] = monitor.rect;
                    let name = if monitor.primary {
                        String::new()
                    } else {
                        monitor.name.clone()
                    };
                    let r = form_row(ui);
                    let pal = surface(ui);
                    let choose = hit(ui, r, egui::Id::new(("display", index)), "选择显示器", true);
                    if choose.hovered() {
                        self.display_preview.hover(&name, &self.monitors);
                        ui.painter().rect_filled(r, 6., pal.hover);
                    }
                    if choose.clicked() {
                        self.s.monitor = name.clone();
                    }
                    let selected = self.s.monitor == name;
                    let c = if selected { pal.accent } else { pal.text };
                    glyph(ui, middle(r, r.left() + 6., 20., 20.), 0, 16., c);
                    label_mid(
                        ui.painter(),
                        r.left_center() + Vec2::new(33., 0.),
                        &format!("显示器 {}", index + 1),
                        13.5,
                        c,
                    );
                    label_mid(
                        ui.painter(),
                        r.left_center() + Vec2::new(116., 0.),
                        &format!("{w} × {h}"),
                        13.5,
                        pal.text,
                    );
                    label_mid(
                        ui.painter(),
                        r.left_center() + Vec2::new(260., 0.),
                        &format!("({x}, {y})"),
                        13.5,
                        pal.muted,
                    );
                    if monitor.primary {
                        label_mid(
                            ui.painter(),
                            r.left_center() + Vec2::new(380., 0.),
                            "主显示器",
                            12.5,
                            pal.muted,
                        );
                    }
                    if selected {
                        glyph(ui, middle(r, r.right() - 27., 20., 20.), 23, 15., c);
                    }
                    outline(ui, r, &choose);
                }
                if ui
                    .radio_value(&mut self.s.monitor, "*".to_string(), "全部显示器")
                    .hovered()
                {
                    self.display_preview.hover("*", &self.monitors);
                }
                form(ui, "全屏控制栏", |ui| {
                    choice(
                        ui,
                        "bar_mode",
                        &mut self.s.bar_mode,
                        &screen_menu::BAR_OPTIONS,
                    );
                });
                if ui.button(ui_copy("刷新显示器")).clicked() {
                    self.monitors = screen_menu::desktop_screens();
                }
            }
            2 => {
                ui.horizontal(|ui| {
                    if ui.button(ui_copy("在桌面点选")).clicked() {
                        self.begin_pick(ui.ctx(), picker::Pick::Window);
                    }
                    if ui.button(ui_copy("刷新窗口")).clicked() {
                        self.windows = desktop::windows();
                    }
                    if ui.button(ui_copy("3 秒后选择前台窗口")).clicked() {
                        self.pick_at = Some(Instant::now() + Duration::from_secs(3));
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                });
                if tick(ui, &mut self.s.window_audio, "仅录制所选固定窗口音频")
                    .on_hover_text("按窗口所属进程及其子进程采集，麦克风可单独开关")
                    .changed()
                    && self.s.window_audio
                {
                    self.s.sound = true;
                }
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.s.window)
                            .desired_width(500.)
                            .hint_text("在列表里选一个窗口，或输入完整标题"),
                    )
                    .changed()
                {
                    self.s.window_id = None;
                    self.s.window_crop = None;
                }
                egui::ScrollArea::vertical()
                    .max_height(170.)
                    .id_salt("windows")
                    .show(ui, |ui| {
                        for t in &self.windows {
                            let response = window_entry(ui, t, self.s.window_id == Some(t.id));
                            if response.clicked() {
                                self.s.choose_window(t, None);
                            }
                        }
                    });
                if let Some(t) = self
                    .s
                    .window_id
                    .and_then(|id| self.windows.iter().find(|t| t.id == id))
                    .cloned()
                {
                    ui.horizontal(|ui| {
                        if ui.button(ui_copy("框选窗口内的区域")).clicked() {
                            self.begin_pick(ui.ctx(), picker::Pick::Part(t.clone()));
                        }
                        if self.s.window_crop.is_some()
                            && ui.button(ui_copy("恢复完整窗口")).clicked()
                        {
                            self.s.choose_window(&t, None);
                        }
                    });
                }
            }
            3 => self.camera_options(ui, false),
            _ => self.audio_options(ui),
        }
    }
    fn camera_options(&mut self, ui: &mut egui::Ui, pip: bool) {
        if pip {
            tick(ui, &mut self.s.pip, "录屏时加入摄像头");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.s.own_camera, false, ui_copy("画中画叠加"));
                ui.radio_value(&mut self.s.own_camera, true, ui_copy("摄像头另存为 MP4"));
            });
        }
        form(ui, "摄像头", |ui| {
            egui::ComboBox::from_id_salt("camera_device")
                .width(276.)
                .selected_text(if self.s.camera.is_empty() {
                    "选择摄像头"
                } else {
                    &self.s.camera
                })
                .show_ui(ui, |ui| {
                    for name in &self.devices {
                        ui.selectable_value(&mut self.s.camera, name.clone(), name);
                    }
                });
            if ui
                .add_enabled(
                    self.camera_scan.is_none(),
                    egui::Button::new(ui_copy("检测设备")),
                )
                .clicked()
            {
                self.camera_list();
            }
        });
        form(ui, "手动输入", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.s.camera)
                    .hint_text("输入设备名称")
                    .desired_width(266.),
            );
        });
        if pip && !self.s.own_camera {
            form(ui, "画面位置", |ui| {
                choice(ui, "pip_pos", &mut self.s.pip_pos, &CORNERS);
                tick(ui, &mut self.s.clean_bg, "绿幕抠像");
            });
            form(ui, "画中画宽度", |ui| {
                ui.add(
                    egui::Slider::new(&mut self.s.pip_width, 96..=800)
                        .step_by(2.)
                        .suffix(" px"),
                );
            });
        }
        if !pip || self.s.pip {
            tick(ui, &mut self.s.live_preview, "实时预览");
            if self.s.live_preview {
                let (box_row, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 126.), Sense::hover());
                let r = middle(box_row, box_row.left() + 116., 224., 126.);
                if ui.is_rect_visible(r) {
                    self.update_view(ui.ctx());
                }
                label_mid(
                    ui.painter(),
                    box_row.left_center(),
                    if pip {
                        "画面预览"
                    } else {
                        "摄像头预览"
                    },
                    13.5,
                    surface(ui).text,
                );
                self.live.paint(ui, r, &self.s);
            }
        }
    }

    fn audio_options(&mut self, ui: &mut egui::Ui) {
        let pal = surface(ui);
        ui.spacing_mut().item_spacing.y = 11.;
        if outlook_context() {
            ui.colored_label(pal.alert, "本次启动使用 Outlook 的应用身份，麦克风已停用。");
            ui.horizontal_wrapped(|ui| {
                if ui.link(ui_copy("打开程序目录")).clicked() {
                    open_file(app_dir());
                }
                ui.label(ui_copy(
                    "退出后，在 Windows 文件资源管理器中双击 ScreenStudio.exe。",
                ));
            });
        }
        for i in 0..2 {
            let items = if i == 0 {
                &self.endpoints.speakers
            } else {
                &self.endpoints.microphones
            };
            let id = &mut self.s.endpoints[i];
            let enabled = if i == 0 {
                &mut self.s.sound
            } else {
                &mut self.s.mic
            };
            let name = if id.is_empty() {
                "Windows 默认设备"
            } else {
                items
                    .iter()
                    .find(|(key, _)| key == id)
                    .map(|(_, n)| n.as_str())
                    .unwrap_or("设备未连接")
            };
            let r = form_row(ui);
            let label = if i == 0 { "系统声音" } else { "麦克风" };
            field(ui, middle(r, r.left(), 112., 34.), label, |ui| {
                tick(ui, enabled, label);
            });
            field(
                ui,
                egui::Rect::from_min_max(r.min + Vec2::new(116., 0.), r.max),
                &format!("device_{i}"),
                |ui| {
                    let width = ui.available_width().min(416.);
                    let name =
                        fit_text(ui.painter(), name, FontId::proportional(13.5), width - 40.);
                    egui::ComboBox::from_id_salt(("endpoint", i))
                        .width(width)
                        .selected_text(name)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(id, String::new(), "Windows 默认设备");
                            for (key, name) in items {
                                ui.selectable_value(id, key.clone(), name);
                            }
                        });
                },
            );
            ui.push_id(("gain", i), |ui| {
                form(ui, "录制音量", |ui| {
                    ui.spacing_mut().slider_width = (ui.available_width() - 80.).clamp(92., 338.);
                    level_control(ui, &mut self.s.volumes[i], 0, 200, " %", *enabled);
                });
            });
            ui.separator();
        }
        if setting_line(ui, "麦克风模式", "刷新设备", |ui| {
            egui::ComboBox::from_id_salt("ptt")
                .width(145.)
                .selected_text(["正常录音", "按住空格讲话", "按住空格静音"][self.s.ptt as usize])
                .show_ui(ui, |ui| {
                    for (i, t) in ["正常录音", "按住空格讲话", "按住空格静音"]
                        .iter()
                        .enumerate()
                    {
                        ui.selectable_value(&mut self.s.ptt, i as u8, *t);
                    }
                });
            tick(ui, &mut self.s.denoise, "降噪");
        }) {
            self.stop_preview();
            self.audio_list();
        }
        form(ui, "独立音轨", |ui| {
            tick(ui, &mut self.s.save_audio, "录屏时另存音频");
            ui.radio_value(&mut self.s.wav, true, ui_copy("WAV"));
            ui.radio_value(&mut self.s.wav, false, ui_copy("M4A"));
        });
        let r = form_row(ui);
        label_mid(ui.painter(), r.left_center(), "编码格式", 13.5, pal.text);
        label_mid(
            ui.painter(),
            r.left_center() + Vec2::new(116., 0.),
            &self.s.audio_desc(),
            13.,
            pal.muted,
        );
    }
    fn format_options(&mut self, ui: &mut egui::Ui) {
        form(ui, "文件类型", |ui| {
            for t in ["MP4", "AVI"] {
                ui.radio_value(&mut self.s.format, t.into(), t);
            }
        });
        form(ui, "视频尺寸", |ui| {
            if self.s.selection_size().is_some() {
                ui.label(format!("原始选区  {} px", self.s.video_size()))
                    .on_hover_text("选区按原始像素录制。奇数尺寸使用 CPU 编码，完整保留边缘。");
                return;
            }
            egui::ComboBox::from_id_salt("size")
                .width(150.)
                .selected_text(ui_copy(&self.s.size))
                .show_ui(ui, |ui| {
                    for t in [
                        "完整屏幕",
                        "1/2 屏幕",
                        "480p",
                        "720p",
                        "1080p",
                        "1440p",
                        "2160p",
                        "适合宽度",
                        "适合高度",
                        "自定义",
                    ] {
                        ui.selectable_value(&mut self.s.size, t.into(), t);
                    }
                });
            if matches!(self.s.size.as_str(), "适合宽度" | "自定义") {
                ui.add(
                    egui::DragValue::new(&mut self.s.custom[0])
                        .range(2..=8192)
                        .prefix("宽 "),
                );
            }
            if matches!(self.s.size.as_str(), "适合高度" | "自定义") {
                ui.add(
                    egui::DragValue::new(&mut self.s.custom[1])
                        .range(2..=8192)
                        .prefix("高 "),
                );
            }
        });
        form(ui, "视频帧率", |ui| {
            number(
                ui,
                "fps",
                &mut self.s.fps,
                &[10, 15, 24, 25, 30, 48, 50, 60, 90, 120],
                "FPS",
            );
            ui.label(ui_copy("自定义"));
            ui.add(
                egui::DragValue::new(&mut self.s.fps)
                    .range(1..=120)
                    .suffix(" fps"),
            );
        });
        form(ui, "H.264 编码器", |ui| {
            choice(ui, "encoder", &mut self.s.encoder, &ENCODERS);
        });
        form(ui, "视频品质", |ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 94.).clamp(130., 295.);
            level_control(ui, &mut self.s.quality, 1, 100, "", true);
        });
        ui.separator();
        form(ui, "AAC 音频", |ui| {
            number(
                ui,
                "abr",
                &mut self.s.bitrate,
                &[64, 96, 128, 160, 192, 256, 320],
                "kbps",
            );
            number(
                ui,
                "rate",
                &mut self.s.audio_rate,
                &[22050, 32000, 44100, 48000],
                "Hz",
            );
        });
        form(ui, "声道", |ui| {
            ui.radio_value(&mut self.s.channels, 2, ui_copy("立体声"));
            ui.radio_value(&mut self.s.channels, 1, ui_copy("单声道"));
        });
        note(ui, "硬件编码器不可用时会自动切换到 CPU。");
    }
    fn logo_options(&mut self, ui: &mut egui::Ui) {
        form(ui, "添加水印", |ui| {
            tick(ui, &mut self.s.logo, "视频图片水印");
            tick(ui, &mut self.s.photo_logo, "截图图片水印");
        });
        form(ui, "水印图片", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.s.logo_path)
                    .desired_width((ui.available_width() - 113.).min(310.))
                    .hint_text("PNG / JPG / BMP"),
            );
            if ui.button(ui_copy("选择图片")).clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .add_filter("水印图片", &["png", "jpg", "jpeg", "bmp"])
                    .pick_file()
                {
                    self.s.logo_path = p.display().to_string();
                    if self.page == 4 {
                        self.s.photo_logo = true;
                    } else {
                        self.s.logo = true;
                    }
                }
            }
        });
        form(ui, "不透明度", |ui| {
            ui.spacing_mut().slider_width = 218.;
            level_control(ui, &mut self.s.opacity, 0, 100, " %", true);
        });
        form(ui, "水印宽度", |ui| {
            ui.spacing_mut().slider_width = 218.;
            level_control(ui, &mut self.s.logo_width, 16, 1024, " px", true);
        });
        form(ui, "左右边距", |ui| {
            ui.spacing_mut().slider_width = 218.;
            level_control(ui, &mut self.s.logo_margin[0], 0, 45, " %", true);
        });
        form(ui, "上下边距", |ui| {
            ui.spacing_mut().slider_width = 218.;
            level_control(ui, &mut self.s.logo_margin[1], 0, 45, " %", true);
        });
        let (r, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 73.), Sense::hover());
        label_mid(
            ui.painter(),
            r.left_center(),
            "放置位置",
            13.5,
            surface(ui).text,
        );
        field(
            ui,
            middle(r, r.left() + 116., 120., 72.),
            "logo_placement",
            |ui| position(ui, &mut self.s.logo_pos),
        );
    }
    fn mouse_options(&mut self, ui: &mut egui::Ui) {
        form(ui, "指针", |ui| {
            tick(ui, &mut self.s.cursor, "显示鼠标指针");
        });
        form(ui, "点击效果", |ui| {
            tick(ui, &mut self.s.clicks, "启用");
            ui.add(egui::Slider::new(&mut self.s.click_radius, 8..=92).text("大小"));
        });
        form(ui, "按键颜色", |ui| {
            for i in 0..2 {
                ui.label(if i == 0 { "左键" } else { "右键" });
                ui.color_edit_button_srgb(&mut self.s.colors[i]);
                tick(
                    ui,
                    &mut self.s.click_sound[i],
                    if i == 0 {
                        "左击音效"
                    } else {
                        "右击音效"
                    },
                );
            }
        });
        form(ui, "鼠标高亮", |ui| {
            tick(ui, &mut self.s.cursor_glow, "启用");
            ui.add(egui::Slider::new(&mut self.s.glow_size, 12..=128).text("大小"));
            ui.color_edit_button_srgb(&mut self.s.colors[2]);
        });
        form(ui, "不透明度", |ui| {
            ui.spacing_mut().slider_width = 179.;
            level_control(ui, &mut self.s.glow_alpha, 5, 100, " %", true);
        });
        let (r, res) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 83.), Sense::click());
        ui.painter().rect_filled(r, 8., surface(ui).bg);
        let pt = res.hover_pos().unwrap_or(r.center());
        let [red, green, blue] = self.s.colors[2];
        let p = ui.painter().with_clip_rect(r);
        if self.s.cursor_glow {
            p.circle_filled(
                pt,
                self.s.glow_size as f32 / 2.,
                Color32::from_rgba_unmultiplied(
                    red,
                    green,
                    blue,
                    (self.s.glow_alpha * 255 / 100) as u8,
                ),
            );
        }
        if self.s.clicks {
            let [r, g, b] = self.s.colors[usize::from(ui.input(|i| i.pointer.secondary_down()))];
            p.circle_stroke(
                pt,
                self.s.click_radius as f32 / 2.,
                Stroke::new(2_f32, Color32::from_rgb(r, g, b)),
            );
        }
        label_mid(
            ui.painter(),
            r.min + Vec2::new(10., 17.),
            "预览",
            12.,
            surface(ui).muted,
        );
        note(ui, "点击声通过系统声音录入。高亮和点击标记在保存时合成。");
    }
    fn timers(&mut self, ui: &mut egui::Ui) {
        Self::heading(ui, "自动结束录制");
        form(ui, "录制时长", |ui| {
            input_time(ui, &mut self.s.stop_after);
        });
        form(ui, "预计文件大小", |ui| {
            ui.add(
                egui::DragValue::new(&mut self.s.max_mb)
                    .range(0..=1000000)
                    .suffix(" MB"),
            );
            ui.label(ui_copy("持续静音"));
            ui.add(
                egui::DragValue::new(&mut self.s.silence_stop)
                    .range(0..=86400)
                    .suffix(" 秒"),
            );
        });
        note(ui, "设为 0 关闭对应条件。静音检测需开启声源。");
        ui.add_space(10.);
        Self::heading(ui, "定时录制");
        form(ui, "当前目标", |ui| {
            ui.add(egui::Label::new(self.short_target()).truncate());
        });
        form(ui, "下次开始", |ui| {
            ui.add(
                egui::DragValue::new(&mut self.schedule[0])
                    .range(0..=23)
                    .suffix(" 时"),
            );
            ui.add(
                egui::DragValue::new(&mut self.schedule[1])
                    .range(0..=59)
                    .suffix(" 分"),
            );
            if ui.button(ui_copy("预约本次录制")).clicked() {
                match self
                    .s
                    .validate(false)
                    .and_then(|_| next_start(chrono::Local::now(), self.schedule))
                {
                    Ok(t) => {
                        self.pending = Some(t);
                        self.apply_settings();
                        self.status =
                            format!("已预约 {}，点击取消定时可取消", t.format("%m-%d %H:%M"));
                    }
                    Err(e) => self.status = e,
                }
            }
        });
        note(
            ui,
            "使用本地时间，仅执行一次。请保持应用运行，电脑处于唤醒状态。",
        );
    }

    fn general_options(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            tick(ui, &mut self.s.top, "窗口置顶");
            tick(ui, &mut self.s.minimize, "录制时最小化");
            tick(ui, &mut self.s.capture_hide, "从录屏中排除本窗口");
        });
        tick(ui, &mut self.s.live_preview, "在首页显示实时预览");
        form(ui, "录制前倒计时", |ui| {
            ui.add(
                egui::DragValue::new(&mut self.s.delay)
                    .range(0..=10)
                    .suffix(" 秒"),
            );
            ui.label(ui_copy("空闲后暂停"));
            ui.add(
                egui::DragValue::new(&mut self.s.idle_pause)
                    .range(0..=3600)
                    .suffix(" 秒"),
            );
        });
        note(ui, "0 秒表示关闭。空闲暂停后，按暂停热键或点击继续。");
        tick(
            ui,
            &mut self.s.fast_capture,
            "优先使用 DXGI 加速桌面与区域采集",
        );
        ui.horizontal(|ui| {
            tick(ui, &mut self.login, "登录 Windows 时打开应用");
            tick(ui, &mut self.s.start_tray, "启动后最小化到托盘");
        });
        tick(
            ui,
            &mut self.s.start_full,
            "手动打开应用后倒计时全屏录制（至少 5 秒）",
        );
        tick(ui, &mut self.s.priority, "提高录制进程优先级");
        tick(ui, &mut self.s.beep, "在开始和结束时播放提示音");
        tick(ui, &mut self.s.tips, "显示底部操作提示");
    }
    fn preset(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("格式预置", |ui| {
            for (i, t) in [
                "标准  ·  CPU 1080p 30",
                "高清  ·  1080p 30",
                "流畅  ·  1080p 60",
                "节省空间  ·  720p 24",
                "原始尺寸  ·  60 FPS",
            ]
            .into_iter()
            .enumerate()
            {
                if ui.button(t).clicked() {
                    self.s.size = ["适合高度", "1080p", "1080p", "720p", "完整屏幕"][i].into();
                    self.s.custom[1] = 1080;
                    self.s.fps = [30, 30, 60, 24, 60][i];
                    self.s.quality = [80, 80, 85, 64, 90][i];
                    self.s.encoder = usize::from(i == 0);
                    self.s.format = "MP4".into();
                    self.s.bitrate = [160, 160, 192, 96, 192][i];
                    self.s.channels = 2;
                    self.s.audio_rate = 44100;
                    self.persist_settings();
                    self.status = "已应用格式预置".into();
                    ui.close_menu();
                }
            }
        });
    }

    fn page_title(&mut self, ui: &mut egui::Ui, title: &str) {
        let pal = surface(ui);
        let r = ui
            .allocate_exact_size(Vec2::new(ui.available_width(), 40.), Sense::hover())
            .0;
        title_mid(ui.painter(), r.left_center(), title, 21., pal.text);
        let save = middle(r, r.right() - 105., 105., 33.);
        if self.page == 5 {
            if action_button(
                ui,
                middle(r, save.left() - 115., 105., 33.),
                "audio_opts",
                "音频格式",
                None,
                true,
            ) {
                self.options(1);
            }
            if r.width() >= 480.
                && action_button(
                    ui,
                    middle(r, save.left() - 230., 105., 33.),
                    "just_audio",
                    "仅录制音频",
                    None,
                    true,
                )
            {
                self.s.mode = 4;
                self.page = 3;
            }
        }
        if self.page == 1 && r.width() >= 370. {
            let label = if self.conflicts.is_empty() {
                "快捷键设置".to_owned()
            } else {
                format!("热键冲突  {}", self.conflicts.len())
            };
            if action_button(
                ui,
                middle(r, save.left() - 115., 105., 33.),
                "general_keys",
                &label,
                None,
                true,
            ) {
                self.options(11);
            }
        }
        let response = hit(ui, save, egui::Id::new("page_save"), "保存设置", true);
        ui.painter().rect_filled(
            save,
            7.,
            if response.hovered() {
                if pal.dark {
                    rgb(0xafd7ff)
                } else {
                    rgb(0x0053af)
                }
            } else {
                pal.accent
            },
        );
        let tone = if pal.dark { NIGHT.bg } else { WHITE };
        glyph(ui, middle(save, save.left() + 13., 16., 16.), 74, 14., tone);
        title_mid(
            ui.painter(),
            save.left_center() + Vec2::new(36., 0.),
            "保存设置",
            13.,
            tone,
        );
        outline(ui, save, &response);
        if response.clicked() {
            self.apply_settings();
        }
    }
    fn folder_row(&mut self, ui: &mut egui::Ui) {
        let row = form_row(ui);
        let narrow = row.width() < 475.;
        let start = row.left() + if narrow { 94. } else { 116. };
        label_mid(
            ui.painter(),
            row.left_center(),
            "输出文件夹",
            13.5,
            surface(ui).text,
        );
        let open = middle(
            row,
            row.right() - if narrow { 71. } else { 105. },
            if narrow { 71. } else { 105. },
            32.,
        );
        let browse = middle(row, open.left() - 74., 64., 32.);
        let w = (browse.left() - 10. - start).max(50.);
        field(ui, middle(row, start, w, 32.), "out_field", |ui| {
            ui.add_sized(
                [w, 32.],
                egui::TextEdit::singleline(&mut self.s.out)
                    .desired_width(w - 12.)
                    .vertical_align(egui::Align::Center),
            );
        });
        if action_button(ui, browse, "browse_path", "浏览", None, true) {
            self.choose_folder();
        }
        if action_button(ui, open, "open_path", "打开", None, true) {
            self.open_dir();
        }
    }
    fn main_page(&mut self, ui: &mut egui::Ui) {
        let pal = surface(ui);
        match self.page {
            1 => {
                self.page_title(ui, "常规设置");
                section(ui, |ui| {
                    self.folder_row(ui);
                    if setting_line(ui, "窗口行为", "高级选项", |ui| {
                        option_pair(
                            ui,
                            &mut self.s.top,
                            "窗口置顶",
                            &mut self.s.minimize,
                            "录制时最小化",
                        )
                    }) {
                        self.options(8);
                    }
                    if setting_line(ui, "文件归档", "输出和命名", |ui| {
                        ui.label(
                            [
                                "保存在输出文件夹",
                                "按录制目标分组",
                                "按媒体类型分组",
                                "按日期分组",
                            ][self.s.group.min(3)],
                        );
                    }) {
                        self.options(9);
                    }
                });
                section(ui, |ui| {
                    if setting_line(ui, "开始倒计时", "定时录制", |ui| {
                        ui.add(
                            egui::DragValue::new(&mut self.s.delay)
                                .range(0..=10)
                                .suffix(" 秒"),
                        );
                    }) {
                        self.options(10);
                    }
                    if setting_line(ui, "自动结束", "更多条件", |ui| {
                        input_time(ui, &mut self.s.stop_after)
                    }) {
                        self.options(10);
                    }
                    note(ui, "时长设为 0 时，按录制热键或点击结束录制。");
                });
                if ui.available_width() < 370. && ui.button(ui_copy("快捷键设置")).clicked() {
                    self.options(11);
                }
            }
            2 => {
                self.page_title(ui, "录像设置");
                section(ui, |ui| {
                    hotkey_row(ui, &mut self.s, 0);
                    hotkey_row(ui, &mut self.s, 1);
                    for n in 0..2 {
                        let r = form_row(ui);
                        let step = ((r.width() - 120.) / 3.).clamp(126., 152.);
                        for j in 0..3 {
                            let (v, label) = match n * 3 + j {
                                0 => (&mut self.s.cursor, "显示鼠标指针"),
                                1 => (&mut self.s.clicks, "鼠标点击效果"),
                                2 => (&mut self.s.cursor_glow, "指针高亮"),
                                3 => (&mut self.s.pip, "摄像头画中画"),
                                4 => (&mut self.s.logo, "图片水印"),
                                _ => (&mut self.s.caption_on, "文字水印"),
                            };
                            let offset = if j == 0 {
                                0.
                            } else {
                                136. + (j - 1) as f32 * step
                            };
                            field(ui, middle(r, r.left() + offset, step, 34.), label, |ui| {
                                tick(ui, v, label);
                            });
                        }
                        let r = if r.width() < 471. { form_row(ui) } else { r };
                        let name = ["鼠标设置", "录制设置"][n];
                        if action_button(
                            ui,
                            middle(r, r.right() - 105., 105., 32.),
                            name,
                            name,
                            None,
                            true,
                        ) {
                            self.options(if n == 0 { 4 } else { 2 });
                        }
                    }
                });
                section(ui, |ui| {
                    if setting_line(ui, "视频", "格式设置", |ui| {
                        ui.label(format!(
                            "{}   ·   {} fps   ·   H.264   ·   {}",
                            self.s.video_size(),
                            self.s.fps,
                            self.s.format
                        ));
                    }) {
                        self.options(1);
                    }
                    form(ui, "音频", |ui| {
                        ui.label(ui_copy(self.s.audio_desc()));
                    });
                    form(ui, "编码器", |ui| {
                        ui.label(format!(
                            "{}   ·   品质 {}",
                            ENCODERS[self.s.encoder], self.s.quality
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            self.preset(ui);
                        });
                    });
                });
            }
            4 => {
                ui.add_enabled_ui(!self.locked(), |ui| {
                    self.page_title(ui, "截图设置");
                    section(ui, |ui| {
                        hotkey_row(ui, &mut self.s, 2);
                        form(ui, "连续截图", |ui| {
                            tick(ui, &mut self.s.repeat, "启用");
                            let mut seconds = self.s.interval_ms as f64 / 1000.;
                            ui.label(ui_copy("间隔"));
                            if ui
                                .add(
                                    egui::DragValue::new(&mut seconds)
                                        .speed(0.1)
                                        .range(0.1..=9999.)
                                        .fixed_decimals(1)
                                        .suffix(" 秒"),
                                )
                                .changed()
                            {
                                self.s.interval_ms = (seconds * 1000.).round() as u64;
                            }
                        });
                        form(ui, "捕捉选项", |ui| {
                            option_pair(
                                ui,
                                &mut self.s.photo_cursor,
                                "显示鼠标指针",
                                &mut self.s.shutter,
                                "快门声",
                            )
                        });
                        if setting_line(ui, "水印", "水印设置", |ui| {
                            tick(ui, &mut self.s.photo_logo, "添加图片水印");
                        }) {
                            self.options(6);
                        }
                    });
                    section(ui, |ui| {
                        form(ui, "图像格式", |ui| {
                            for f in ["PNG", "JPEG", "BMP"] {
                                ui.radio_value(&mut self.s.image, f.into(), f);
                            }
                        });
                        form(ui, "JPEG 品质", |ui| {
                            if self.s.image != "JPEG" {
                                ui.disable();
                            }
                            if ui
                                .radio_value(&mut self.s.jpeg_preset, 0, ui_copy("一般"))
                                .changed()
                            {
                                self.s.jpeg_quality = 75;
                            }
                            if ui
                                .radio_value(&mut self.s.jpeg_preset, 1, ui_copy("高品质"))
                                .changed()
                            {
                                self.s.jpeg_quality = 92;
                            }
                            ui.radio_value(&mut self.s.jpeg_preset, 2, ui_copy("自定义"));
                            ui.spacing_mut().slider_width =
                                (ui.available_width() - 78.).clamp(62., 118.);
                            if level_control(ui, &mut self.s.jpeg_quality, 20, 100, " %", true) {
                                self.s.jpeg_preset = 2;
                            }
                        });
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    let running = self.repeat_at.is_some();
                    let title = if running {
                        "停止连续截图"
                    } else if self.s.repeat {
                        "开始连续截图"
                    } else {
                        "立即截图"
                    };
                    if accent_button(ui, title).clicked() {
                        self.photo_action(ui.ctx());
                    }
                    if running {
                        note(
                            ui,
                            format!("已保存 {} 张，按 Esc 或再次点击可停止", self.photo_count),
                        );
                    } else {
                        note(ui, "连续截图可用 Esc、截图热键或顶部停止按钮结束。");
                    }
                });
            }
            5 => {
                self.page_title(ui, "音频设置");
                section(ui, |ui| self.audio_options(ui));
                if ui.available_width() < 480. && ui.button(ui_copy("仅录制音频")).clicked() {
                    self.s.mode = 4;
                    self.page = 3;
                }
            }
            _ => {
                ui.add_space(12.);
                let r = ui
                    .allocate_exact_size(Vec2::new(ui.available_width(), 86.), Sense::hover())
                    .0;
                ui.painter().image(
                    self.logo.id(),
                    middle(r, r.left(), 62., 62.),
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                    WHITE,
                );
                title_mid(
                    ui.painter(),
                    r.left_center() + Vec2::new(80., -12.),
                    "Screen Studio",
                    25.,
                    pal.text,
                );
                label_mid(
                    ui.painter(),
                    r.left_center() + Vec2::new(80., 16.),
                    "Windows  ·  单文件便携版",
                    13.,
                    pal.muted,
                );
                section(ui, |ui| {
                    form(ui, "录制方式", |ui| {
                        ui.label(ui_copy("区域、全屏、窗口、摄像头和仅音频"));
                    });
                    form(ui, "录制引擎", |ui| {
                        ui.label(ui_copy("DXGI / GDI   ·   WASAPI   ·   FFmpeg 7.1"));
                    });
                    form(ui, "保存位置", |ui| {
                        ui.label(ui_copy("录制文件保存在本机"));
                        if ui.button(ui_copy("打开输出文件夹")).clicked() {
                            self.open_dir();
                        }
                    });
                });
                if ui.button(ui_copy("自定义快捷键")).clicked() {
                    self.options(11);
                }
            }
        }
    }
    fn settings_window(&mut self, ctx: &egui::Context) {
        let pal = scheme(self.s.dark_ui);
        if !self.settings || self.picker.is_some() {
            return;
        }
        let mut open = true;
        let mut commit = false;
        let mut reset = false;
        let mut cancel = false;
        let tabs = [
            "录制目标",
            "格式",
            "音频",
            "摄像头",
            "鼠标",
            "按键",
            "水印",
            "文字",
            "选项",
            "输出",
            "定时",
            "快捷键",
        ];
        let group: &[usize] = match self.tab {
            0 => &[0],
            1 => &[1],
            _ if self.advanced => &[8, 9, 10, 11],
            _ => &[2, 3, 4, 5, 6, 7, 8],
        };
        let width = (ctx.screen_rect().width() - 74.).clamp(376., 572.);
        let title = match self.tab {
            0 => "录制目标",
            1 => "格式设置",
            _ if self.advanced => "高级选项",
            _ => "录制设置",
        };
        // Keep the modal opaque and its background quiet while the window is open.
        ctx.layer_painter(egui::LayerId::background()).rect_filled(
            ctx.screen_rect(),
            0.,
            Color32::from_rgba_unmultiplied(8, 20, 43, if pal.dark { 100 } else { 51 }),
        );
        egui::Window::new(title)
            .id(egui::Id::new("studio_options"))
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .fade_in(false)
            .fade_out(false)
            .default_width(width)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(pal.card)
                    .inner_margin(22.),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                let r = form_row(ui);
                title_mid(ui.painter(), r.left_center(), title, 19., pal.text);
                if icon_button(
                    ui,
                    middle(r, r.right() - 28., 28., 28.),
                    "dismiss_dialog",
                    10,
                    "关闭设置",
                ) {
                    open = false;
                }
                if group.len() > 1 {
                    let row = form_row(ui);
                    let step = (row.width() / group.len() as f32).min(80.);
                    for (n, &i) in group.iter().enumerate() {
                        let r = middle(row, row.left() + n as f32 * step, step - 4., 33.);
                        let res = hit(ui, r, egui::Id::new(("option_tab", i)), tabs[i], true);
                        let active = self.tab == i;
                        if active || res.hovered() {
                            ui.painter().rect_filled(
                                r,
                                6.,
                                if active { pal.selected } else { pal.hover },
                            );
                        }
                        paint_label(
                            ui.painter(),
                            r.center(),
                            Align2::CENTER_CENTER,
                            tabs[i],
                            if active {
                                semibold(13.5)
                            } else {
                                FontId::proportional(13.5)
                            },
                            if active { pal.accent } else { pal.text },
                        );
                        if res.clicked() {
                            self.options(i);
                        }
                        outline(ui, r, &res);
                    }
                }
                ui.separator();
                let vh = (ctx.screen_rect().height() - if group.len() > 1 { 248. } else { 203. })
                    .clamp(140., 408.);
                egui::ScrollArea::both()
                    .id_salt(("config", self.tab))
                    .max_height(vh)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(width.max(518.));
                        ui.spacing_mut().item_spacing.y = 11.;
                        match self.tab {
                            0 => self.target_settings(ui),
                            1 => self.format_options(ui),
                            2 => self.audio_options(ui),
                            3 => self.camera_options(ui, true),
                            4 => self.mouse_options(ui),
                            5 => {
                                tick(ui, &mut self.s.show_shortcuts, "在录屏中显示演示快捷键");
                                note(
                                    ui,
                                    "显示翻页键、左右方向键、Esc、F5 和 Ctrl + A、C、V、S、Z。",
                                );
                                ui.horizontal(|ui| {
                                    position(ui, &mut self.s.key_pos);
                                    ui.add(
                                        egui::Slider::new(&mut self.s.key_font, 20..=82)
                                            .text("字号"),
                                    );
                                });
                            }
                            6 => self.logo_options(ui),
                            7 => {
                                tick(ui, &mut self.s.caption_on, "在视频上叠加文字");
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.s.caption)
                                        .desired_width(490.)
                                        .desired_rows(3)
                                        .hint_text("输入文字水印"),
                                );
                                ui.horizontal(|ui| {
                                    if ui.button(ui_copy("插入日期")).clicked() {
                                        self.s.caption.push_str("{日期}");
                                    }
                                    if ui.button(ui_copy("插入时间")).clicked() {
                                        self.s.caption.push_str("{时间}");
                                    }
                                    if ui.button(ui_copy("清空")).clicked() {
                                        self.s.caption.clear();
                                    }
                                });
                                ui.horizontal(|ui| {
                                    choice(ui, "caption_pos", &mut self.s.caption_pos, &CORNERS);
                                    ui.add(
                                        egui::Slider::new(&mut self.s.font_size, 12..=96)
                                            .text("字号"),
                                    );
                                });
                                let (r, _) =
                                    ui.allocate_exact_size(Vec2::new(495., 99.), Sense::hover());
                                ui.painter().rect_filled(r, 6., surface(ui).bg);
                                let align = [
                                    Align2::LEFT_TOP,
                                    Align2::RIGHT_TOP,
                                    Align2::LEFT_BOTTOM,
                                    Align2::RIGHT_BOTTOM,
                                ][self.s.caption_pos];
                                ui.painter().with_clip_rect(r).text(
                                    align.pos_in_rect(&r.shrink(9.)),
                                    align,
                                    &self.s.caption,
                                    FontId::proportional(
                                        (self.s.font_size as f32 * 0.55).clamp(11., 31.),
                                    ),
                                    surface(ui).text,
                                );
                            }
                            8 => self.general_options(ui),
                            9 => self.output_settings(ui),
                            10 => self.timers(ui),
                            _ => {
                                for i in 0..6 {
                                    hotkey_row(ui, &mut self.s, i);
                                }
                                note(ui, "取消勾选可释放热键。组合重复时，只启用新设置的动作。");
                            }
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    reset = ui.button(ui_copy("重置此页")).clicked();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        cancel = ui.button(ui_copy("取消")).clicked();
                        commit = accent_button(ui, "应用设置").clicked();
                    });
                });
            });
        if reset {
            let d = Settings::default();
            let s = &mut self.s;
            match self.tab {
                0 => {
                    s.mode = 1;
                    s.rect = d.rect;
                    s.monitor.clear();
                    s.window.clear();
                    s.window_id = None;
                    s.window_crop = None;
                    s.following = false;
                    s.window_audio = false;
                    s.follow_size = d.follow_size;
                    s.bar_mode = 0;
                }
                1 => {
                    s.format = d.format;
                    s.encoder = 0;
                    s.size = d.size;
                    s.custom = d.custom;
                    s.quality = 80;
                    s.fps = 30;
                    s.audio_rate = d.audio_rate;
                    s.bitrate = 160;
                    s.channels = 2;
                }
                2 => {
                    s.sound = true;
                    s.mic = false;
                    s.endpoints = d.endpoints;
                    s.volumes = d.volumes;
                    s.denoise = false;
                    s.ptt = 0;
                    s.save_audio = false;
                    s.wav = true;
                }
                3 => {
                    s.camera.clear();
                    s.pip = false;
                    s.own_camera = false;
                    s.clean_bg = false;
                    s.pip_width = d.pip_width;
                    s.pip_pos = d.pip_pos;
                }
                4 => {
                    s.cursor = true;
                    s.clicks = false;
                    s.cursor_glow = false;
                    s.colors = d.colors;
                    s.click_radius = d.click_radius;
                    s.glow_alpha = d.glow_alpha;
                    s.glow_size = d.glow_size;
                    s.click_sound = d.click_sound;
                }
                5 => {
                    s.show_shortcuts = false;
                    s.key_pos = d.key_pos;
                    s.key_font = d.key_font;
                }
                6 => {
                    s.logo = false;
                    s.photo_logo = false;
                    s.logo_path.clear();
                    s.logo_width = d.logo_width;
                    s.logo_pos = 8;
                    s.logo_margin = d.logo_margin;
                    s.opacity = d.opacity;
                }
                7 => {
                    s.caption.clear();
                    s.caption_on = false;
                    s.font_size = d.font_size;
                    s.caption_pos = 0;
                }
                8 => {
                    s.top = false;
                    s.minimize = false;
                    s.delay = 0;
                    s.idle_pause = 0;
                    s.fast_capture = true;
                    s.priority = false;
                    s.beep = false;
                    s.tips = true;
                    s.capture_hide = false;
                    s.live_preview = d.live_preview;
                    s.start_tray = false;
                    s.start_full = false;
                }
                9 => {
                    s.out = d.out;
                    s.group = 0;
                    s.naming = 0;
                    s.prefix = d.prefix;
                    s.cache = false;
                }
                10 => {
                    s.stop_after = 0;
                    s.silence_stop = 0;
                    s.max_mb = 0;
                }
                _ => s.keys = key_defaults(),
            }
        }
        if commit {
            if self.tab == 0 && self.s.mode == 2 && !self.prepare_target(ctx, None) {
                return;
            }
            if self.tab == 0 {
                self.finish_target();
            } else {
                self.apply_settings();
            }
            if self.login != self.login_prev {
                let desired = self.login;
                match thread::spawn(move || shell::login(desired)).join() {
                    Ok(Ok(())) => self.login_prev = self.login,
                    _ => {
                        self.login = self.login_prev;
                        self.status = "启动快捷方式未能更新".into();
                    }
                }
            }
        } else if !open || cancel || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if let Some(previous) = self.previous.take() {
                self.s = previous;
            }
            self.settings = false;
            self.pick_at = None;
            self.login = self.login_prev;
        }
    }

    fn begin_annotation(&mut self, pen: bool, screen: [i32; 4]) {
        if let Some(canvas) = self.canvas.as_mut().filter(|c| c.screen == screen) {
            canvas.select(pen);
        } else {
            self.canvas = Some(annotation::Canvas::new(screen, pen));
        }
        self.edge_monitor = Some(screen);
    }
    fn full_screen_bar(&mut self, ctx: &egui::Context) {
        if self.s.mode != 1
            || self.photo.is_some() && self.repeat_at.is_none()
            || self.picker.is_some()
            || self.settings
            || self.compact
            || self.closing
            || self.s.bar_mode == 2
        {
            if self.menu.as_ref().is_some_and(|m| m.top) {
                self.menu = None;
            }
            self.edge_until = None;
            self.edge_surface.hide();
            return;
        }
        let demo = self.shot.is_some() && self.preview_bar;
        if self.shot.is_some() && !demo {
            self.edge_surface.hide();
            return;
        }
        let mouse = if demo {
            [0, 0]
        } else {
            let Some(p) = desktop::mouse_pos() else {
                self.edge_surface.hide();
                return;
            };
            p
        };
        let Some(screen) = self.edge_screen(mouse) else {
            self.edge_surface.hide();
            return;
        };
        let scale = desktop::scale_at(screen, ctx.pixels_per_point());
        let mut bar = top_strip::rect(screen, scale);
        let over = desktop::contains(bar, mouse);
        let at_top = top_strip::in_trigger(screen, bar, mouse);
        let now = Instant::now();
        let menu_open = self.menu.as_ref().is_some_and(|m| m.top);
        if !over {
            self.edge_dismissed = false;
        }
        if self.edge_dismissed && !menu_open {
            self.edge_surface.hide();
            return;
        }
        let pinned = self.s.bar_mode == 1;
        if (at_top && self.title_drag.is_none()) || menu_open || over && self.edge_until.is_some() {
            self.edge_until = Some(now + Duration::from_millis(410));
            self.edge_monitor = Some(screen);
        }
        if !demo
            && !pinned
            && !menu_open
            && !self.canvas.as_ref().is_some_and(|c| c.active)
            && !self.edge_until.is_some_and(|until| until >= now)
        {
            self.edge_until = None;
            self.edge_monitor = None;
            self.edge_surface.hide();
            return;
        }
        if menu_open {
            bar[3] = (470. * scale).round() as i32;
        }
        let size = if self.s.monitor == "*" {
            desktop::screen("*").unwrap_or(screen)
        } else {
            screen
        };
        let dimension = format!("{}×{}", size[2], size[3]);
        let name = format!("全屏录制 · Screen Studio {}", std::process::id());
        let builder = picker::viewport(&name, bar, scale)
            .with_transparent(false)
            .with_active(false);
        let mut cmd = None;
        let mut mode = None;
        let locked = self.locked();
        let paused = self.rec.as_ref().is_some_and(|r| r.phase == Phase::Paused);
        let recording = self.rec.is_some() || self.pending.is_some();
        let status = if self.pending.is_some() {
            format!("倒计时 [{}]", self.time_label())
        } else if self.rec.is_some() {
            format!("{} [{}]", self.state_label(), self.time_label())
        } else {
            self.state_label()
        };
        let tools = [
            (24, "录制菜单"),
            (
                if pinned { 26 } else { 25 },
                if pinned {
                    "取消固定"
                } else {
                    "固定控制栏"
                },
            ),
            (0, "选择尺寸"),
            (27, "添加马赛克"),
            (
                if paused { 16 } else { 9 },
                if paused {
                    "视频录制 · 继续"
                } else {
                    "视频录制 · 暂停"
                },
            ),
            (
                if recording { 29 } else { 30 },
                if recording {
                    "视频录制 · 停止"
                } else {
                    "视频录制 · 开始"
                },
            ),
            (8, "捕捉图像"),
            (28, "绘制模式"),
            (10, "隐藏控制栏"),
        ];
        // Keep the last visible frame opaque. On timeout hide the native
        // window before eframe releases its OpenGL surface.
        let background = scheme(self.s.dark_ui);
        let drawing = self.canvas.as_ref().filter(|c| c.active).map(|c| c.pen);
        let paint = |c: &egui::Context, cmd: &mut Option<usize>| {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(if demo { background.bg } else { background.card }))
                .show(c, |ui| {
                    let origin = if demo {
                        egui::pos2((c.screen_rect().width() - 526.) / 2., 0.)
                    } else {
                        egui::Pos2::ZERO
                    };
                    let width = if demo { 526. } else { ui.max_rect().width() };
                    let pal = surface(ui);
                    let r = egui::Rect::from_min_size(origin, Vec2::new(width, 34.));
                    let p = ui.painter().clone();
                    let rounding = egui::Rounding {
                        nw: 0.,
                        ne: 0.,
                        sw: 10.,
                        se: 10.,
                    };
                    p.rect(
                        r.shrink(0.5),
                        rounding,
                        pal.card,
                        Stroke::new(1_f32, pal.control),
                    );
                    let mut hint = &status[..];
                    let unit = (width / 16.).min(32.);
                    let start = r.left() + 10.;
                    let end = r.right() - 10.;
                    for (i, &(kind, help)) in tools.iter().enumerate() {
                        let (x, w) = match i {
                            0 => (start, unit),
                            1 => (start + unit, unit),
                            2 => (start + unit * 2. + 4., unit * 2.85),
                            3 => (start + unit * 4.85 + 9., unit),
                            _ => (
                                end - unit * (9 - i) as f32 - if i < 8 { 7. } else { 0. },
                                unit,
                            ),
                        };
                        let button = middle(r, x, w, 30.);
                        let response = hit(
                            ui,
                            button,
                            egui::Id::new(("float_cmd", i)),
                            help,
                            !menu_open,
                        );
                        let hover = response.hovered() && !menu_open;
                        let active = i == 1 && pinned
                            || i == 3 && drawing == Some(false)
                            || i == 7 && drawing == Some(true);
                        if hover {
                            hint = help;
                        }
                        if hover || active || i == 5 {
                            let fill = if i == 5 || hover && i == 8 {
                                RECORD
                            } else if active {
                                pal.selected
                            } else {
                                pal.hover
                            };
                            p.rect_filled(button.shrink(1.5), 6., fill);
                        }
                        if i == 2 {
                            paint_label(
                                &p,
                                button.center(),
                                Align2::CENTER_CENTER,
                                &dimension,
                                semibold(12.5),
                                pal.text,
                            );
                        } else {
                            let color = if i == 5 || i == 8 && hover {
                                WHITE
                            } else if active || hover {
                                pal.accent
                            } else if i == 4 && !recording {
                                pal.control
                            } else {
                                pal.text
                            };
                            glyph(ui, button, kind, if i == 8 { 12. } else { 15.5 }, color);
                        }
                        if response.clicked() && !menu_open {
                            *cmd = Some(i);
                        }
                    }
                    for x in [
                        start + 2. * unit + 2.,
                        start + 4.85 * unit + 7.,
                        end - unit - 3.,
                    ] {
                        rule(&p, r, x, 16., pal.border);
                    }
                    let center = egui::Rect::from_min_max(
                        egui::pos2(start + unit * 5.85 + 10., r.top()),
                        egui::pos2(end - unit * 5. - 9., r.bottom()),
                    );
                    let tone = if hint != status {
                        pal.accent
                    } else if recording {
                        pal.danger
                    } else {
                        pal.muted
                    };
                    let message =
                        fit_text(&p, hint, FontId::proportional(12.5), center.width() - 2.);
                    paint_label(
                        &p,
                        center.center(),
                        Align2::CENTER_CENTER,
                        &message,
                        FontId::proportional(12.5),
                        tone,
                    );
                });
        };
        if demo {
            paint(ctx, &mut cmd);
        } else {
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("top_recorder"),
                builder,
                |c, _| {
                    let handle =
                        picker::place(&name, bar, self.s.capture_hide || self.repeat_at.is_some());
                    c.request_repaint_after(Duration::from_millis(if over { 16 } else { 60 }));
                    paint(c, &mut cmd);
                    if c.input(|i| i.viewport().close_requested()) {
                        cmd = Some(8);
                    }
                    if menu_open {
                        mode = self.draw_modes(c, true);
                    }
                    if let Some(raw) = handle {
                        let panels = self
                            .menu
                            .as_ref()
                            .filter(|menu| menu.top)
                            .map_or([None; 2], |menu| menu.panels);
                        self.edge_surface.clip(raw, bar[2], scale, panels);
                    }
                },
            );
        }
        if let Some(action) = mode {
            self.choose_mode(ctx, action);
        }
        match cmd {
            Some(0) => self.open_modes(true, None),
            Some(1) => self.set_bar_mode(if pinned { 0 } else { 1 }),
            Some(2) => self.open_modes(true, Some(2)),
            Some(3) => self.begin_annotation(false, screen),
            Some(4) => self.pause(),
            Some(5) => self.toggle(ctx),
            Some(6) => self.photo_action(ctx),
            Some(7) => self.begin_annotation(true, screen),
            Some(8) => {
                self.set_bar_mode(0);
                self.edge_surface.hide();
                self.edge_dismissed = true;
                self.edge_until = None;
            }
            _ => {}
        }
        if locked && self.rec.is_some() {
            ctx.request_repaint_after(Duration::from_millis(32));
        }
    }
    fn edge_screen(&self, mouse: [i32; 2]) -> Option<[i32; 4]> {
        if self.s.monitor != "*" {
            return desktop::screen(&self.s.monitor).ok();
        }
        if self.s.bar_mode == 1 || self.menu.as_ref().is_some_and(|m| m.top) {
            if let Some(screen) = self.edge_monitor {
                return Some(screen);
            }
        }
        self.monitors
            .iter()
            .find(|m| desktop::contains(m.rect, mouse))
            .or_else(|| self.monitors.first())
            .map(|m| m.rect)
    }

    fn capture_frame(&mut self, ctx: &egui::Context) {
        let pal = scheme(self.s.dark_ui);
        if self.s.follows()
            || self.display_preview.visible()
            || !self.show_frame
            || self.settings
            || self.picker.is_some()
            || self.compact
            || self.closing
            || self.shot.is_some()
        {
            self.native_frame = None;
            return;
        }
        let area = match self.s.mode {
            0 => Some(self.s.rect),
            2 => self
                .s
                .window_id
                .and_then(desktop::client_rect)
                .and_then(|r| desktop::bounds(r, self.s.window_crop)),
            _ => None,
        };
        let Some(area) = area else {
            self.native_frame = None;
            if self.parked {
                self.return_to_main(ctx);
            }
            return;
        };
        let Ok(world) = desktop::screen("*") else {
            return;
        };
        let [x, y, w, h] = area;
        let monitor = self
            .monitors
            .iter()
            .find(|m| desktop::contains(m.rect, [x + w / 2, y + h / 2]))
            .map(|m| m.rect)
            .unwrap_or(world);
        let scale = desktop::scale_at(monitor, ctx.pixels_per_point());
        let locked = self.locked();
        let is_area = self.s.mode == 0;
        let paused = self.rec.as_ref().is_some_and(|r| r.phase == Phase::Paused);
        let color = if paused || self.pending.is_some() {
            scheme(self.s.dark_ui).alert
        } else if self.rec.is_some() {
            scheme(self.s.dark_ui).danger
        } else {
            scheme(self.s.dark_ui).accent
        };
        if self.native_frame.is_none() {
            match selection_ui::Outline::new() {
                Ok(frame) => self.native_frame = Some(frame),
                Err(e) => {
                    self.status = e;
                    self.show_frame = false;
                    self.return_to_main(ctx);
                    return;
                }
            }
        }
        if let Some(frame) = self.native_frame.as_mut() {
            if let Err(e) = frame.update(area, (2. * scale).ceil() as i32, color) {
                self.status = e;
                self.native_frame = None;
                self.show_frame = false;
                self.return_to_main(ctx);
                return;
            }
        }
        let bar = picker::bar_rect(area, monitor, scale);
        let name = format!("录制控制条 · Screen Studio {}", std::process::id());
        let view = picker::viewport(&name, bar, scale).with_active(false);
        let mut action = None;
        let mut begin = None;
        let mut release = false;
        use picker::Command::*;
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("capture_controls"),
            view,
            |c, _| {
                let _ = picker::place(&name, bar, true);
                if c.input(|i| i.viewport().close_requested() || i.key_pressed(egui::Key::Escape)) {
                    action = Some(if self.pending.is_some() {
                        Record
                    } else if self.repeat_at.is_some() {
                        Snapshot
                    } else {
                        Hide
                    });
                }
                if self.frame_drag.is_some() {
                    c.request_repaint_after(Duration::from_millis(16));
                }
                egui::CentralPanel::default()
                    .frame(egui::Frame::none().fill(pal.card))
                    .show(c, |ui| {
                        let r = ui.max_rect();
                        let side = (r.width() / 11.).min(35.).min(r.height() - 3.);
                        let mut right = r.right() - 4.;
                        for (i, kind, label, command) in [
                            (0, 10, "收起选区并返回主窗口", Hide),
                            (3, 47, "返回主窗口", Restore),
                            (1, 8, "截图", Snapshot),
                            (
                                2,
                                if paused { 16 } else { 9 },
                                if paused { "继续" } else { "暂停" },
                                Pause,
                            ),
                        ] {
                            if i == 2 && self.rec.is_none() {
                                continue;
                            }
                            right -= side;
                            let b = egui::Rect::from_center_size(
                                egui::pos2(right + side / 2., r.center().y),
                                Vec2::splat(side),
                            );
                            if icon_button(ui, b, &format!("bar_{i}"), kind, label) {
                                action = Some(command);
                            }
                        }
                        let button_width = (r.width() * 0.215).min(94.);
                        right -= button_width + 3.;
                        let rec = egui::Rect::from_center_size(
                            egui::pos2(right + button_width / 2., r.center().y),
                            Vec2::new(button_width, side - 3.),
                        );
                        let saving = self.rec.as_ref().is_some_and(|r| r.phase == Phase::Saving);
                        let res = hit(
                            ui,
                            rec,
                            egui::Id::new("bar_record"),
                            self.recording_text(),
                            !saving,
                        )
                        .on_hover_text(self.s.keys[0].label());
                        ui.painter().rect_filled(
                            rec,
                            7.,
                            if res.hovered() { rgb(0xbe1733) } else { RECORD },
                        );
                        let label = if saving {
                            "保存中…"
                        } else if self.pending.is_some() {
                            "取消等待"
                        } else if self.rec.is_some() {
                            "停止录制"
                        } else {
                            "开始录制"
                        };
                        paint_label(
                            ui.painter(),
                            rec.center(),
                            Align2::CENTER_CENTER,
                            label,
                            semibold(13.5),
                            WHITE,
                        );
                        if res.clicked() && !saving {
                            action = Some(Record);
                        }
                        let mut left = r.left() + 5.;
                        if !locked {
                            let b = egui::Rect::from_center_size(
                                egui::pos2(left + side / 2., r.center().y),
                                Vec2::splat(side),
                            );
                            if icon_button(ui, b, "repick_target", 14, "重新选择") {
                                action = Some(Reselect);
                            }
                            left += side;
                            if is_area {
                                let b = b.translate(Vec2::new(side, 0.));
                                let res = ui
                                    .interact(b, egui::Id::new("resize_target"), Sense::drag())
                                    .on_hover_cursor(egui::CursorIcon::ResizeNwSe)
                                    .on_hover_text("拖动调整宽高");
                                let center = b.center();
                                for d in [0., 5., 10.] {
                                    ui.painter().line_segment(
                                        [
                                            center + Vec2::new(7., -7. + d),
                                            center + Vec2::new(-7. + d, 7.),
                                        ],
                                        Stroke::new(1.5_f32, scheme(self.s.dark_ui).accent),
                                    );
                                }
                                if res.drag_started() {
                                    begin = Some(true);
                                }
                                release |= res.drag_stopped();
                                left += side;
                            }
                            right -= side + 4.;
                            if icon_button(
                                ui,
                                egui::Rect::from_center_size(
                                    egui::pos2(right + side / 2., r.center().y),
                                    Vec2::splat(side),
                                ),
                                "bar_options",
                                1,
                                "录制目标设置",
                            ) {
                                action = Some(Options);
                            }
                        }
                        let middle = egui::Rect::from_min_max(
                            egui::pos2(left, r.top()),
                            egui::pos2(right, r.bottom()),
                        );
                        let text = if self.repeat_at.is_some() && self.rec.is_none() {
                            format!("连拍 {} 张", self.photo_count)
                        } else if locked {
                            format!("{}  {}", self.state_label(), self.time_label())
                        } else {
                            format!("{w} × {h}")
                        };
                        paint_label(
                            &ui.painter().with_clip_rect(middle),
                            middle.center(),
                            Align2::CENTER_CENTER,
                            &text,
                            FontId::proportional(14.),
                            color,
                        );
                        if is_area && !locked {
                            let res = ui
                                .interact(middle, egui::Id::new("move_target"), Sense::drag())
                                .on_hover_cursor(egui::CursorIcon::Grab)
                                .on_hover_text("拖动尺寸标签移动录制区域");
                            if res.drag_started() {
                                begin = Some(false);
                            }
                            release |= res.drag_stopped();
                        }
                    });
            },
        );
        if let Some(resize) = begin {
            if let Some(point) = desktop::mouse_pos() {
                self.frame_drag = Some(picker::Drag {
                    point,
                    original: area,
                    resize,
                });
            }
        }
        if let Some(d) = self.frame_drag {
            if !locked && is_area {
                if let Some(p) = desktop::mouse_pos() {
                    self.s.rect = picker::move_rect(
                        d.original,
                        [p[0] - d.point[0], p[1] - d.point[1]],
                        world,
                        d.resize,
                    );
                }
            }
            if locked || release || unsafe { GetAsyncKeyState(1) >= 0 } {
                self.frame_drag = None;
                self.s.remember(self.s.rect);
                self.persist_settings();
            }
        }
        match action {
            Some(Record) => self.toggle(ctx),
            Some(Pause) => self.pause(),
            Some(Snapshot) => self.photo_action(ctx),
            Some(Reselect) => self.choose_target(ctx, self.s.mode),
            Some(Options) => {
                self.return_to_main(ctx);
                self.options(0);
            }
            Some(Restore) => self.return_to_main(ctx),
            Some(Hide) => {
                self.show_frame = false;
                self.native_frame = None;
                self.return_to_main(ctx);
            }
            None => {}
        }
    }

    fn return_to_main(&mut self, ctx: &egui::Context) {
        self.in_tray = false;
        self.parked = false;
        if self.compact {
            self.set_compact(ctx);
        }
        selection_ui::restore();
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn begin_pick(&mut self, ctx: &egui::Context, kind: picker::Pick) {
        if self.locked() || self.picker.is_some() || self.photo.is_some() {
            return;
        }
        self.menu = None;
        self.display_preview.clear();
        self.native_frame = None;
        self.frame_drag = None;
        self.pick_at = None;
        self.edge_monitor = None;
        self.edge_until = None;
        self.edge_surface.hide();
        self.stop_preview();
        match picker::Picker::new(kind, ctx, self.after_pick) {
            Ok(picker) => {
                self.picker = Some(picker);
                ctx.request_repaint();
            }
            Err(e) => {
                self.after_pick = None;
                self.status = e;
                self.return_to_main(ctx);
            }
        }
    }

    fn select_region(&mut self, ctx: &egui::Context) {
        let Some(selection) = self.picker.as_ref().and_then(picker::Picker::poll) else {
            return;
        };
        self.picker = None;
        match selection {
            Ok(picker::Selection::Area(rect)) => self.set_area(rect),
            Ok(picker::Selection::Window(t, crop)) => self.set_window(&t, crop),
            cancelled => {
                self.status = cancelled
                    .err()
                    .unwrap_or_else(|| "已取消，保留原录制目标".into());
                self.after_pick = None;
                self.return_to_main(ctx);
                return;
            }
        }
        self.parked = true;
        if self.compact {
            self.set_compact(ctx);
        }
        if let Some(intent) = self.after_pick.take() {
            match intent {
                Intent::Record => self.toggle(ctx),
                Intent::Snapshot => {
                    self.photo_minimized = true;
                    self.photo_action(ctx);
                }
            }
        }
        ctx.request_repaint();
    }

    fn finish_target(&mut self) {
        self.pick_at = None;
        if self.s.mode == 0 && !self.s.following {
            self.s.remember(self.s.rect);
        }
        self.apply_settings();
        self.canvas = None;
        self.show_frame = matches!(self.s.mode, 0 | 2) && !self.s.follows();
        self.monitors = screen_menu::desktop_screens();
        if self.s.mode == 1 {
            self.display_preview
                .confirm(&self.s.monitor, &self.monitors);
        } else {
            self.display_preview.clear();
        }
        self.edge_monitor = None;
        self.edge_until = None;
        self.edge_dismissed = false;
        self.status = format!("已选择 {}，点击开始录制", self.s.target());
    }
    fn set_area(&mut self, rect: [i32; 4]) {
        self.s.mode = 0;
        self.s.following = false;
        self.s.rect = rect;
        self.finish_target();
    }
    fn set_window(&mut self, t: &desktop::Target, crop: Option<[i32; 4]>) {
        self.s.choose_window(t, crop);
        self.finish_target();
    }
    fn set_screen(&mut self, name: String) {
        self.s.mode = 1;
        self.s.monitor = name;
        self.finish_target();
    }
    fn choose_target(&mut self, ctx: &egui::Context, mode: usize) {
        if self.locked() {
            return;
        }
        match mode {
            0 => self.begin_pick(ctx, picker::Pick::Area),
            2 => self.begin_pick(ctx, picker::Pick::Window),
            1 if self.s.mode != 1 => self.set_screen(self.s.monitor.clone()),
            4 => {
                self.s.mode = 4;
                self.canvas = None;
                self.show_frame = false;
                self.navigate(5);
                self.persist_settings();
            }
            _ => {
                self.options(0);
                self.s.mode = mode;
                self.options(0);
            }
        }
    }
    fn open_modes(&mut self, top: bool, branch: Option<usize>) {
        if self.menu.is_some() {
            self.menu = None;
            return;
        }
        let at = if top {
            egui::pos2(12., 43.)
        } else {
            egui::pos2(20., 113.)
        };
        self.menu = Some(screen_menu::Menu::new(top, at, branch));
        self.menu_since = self.frames;
    }
    fn draw_modes(&mut self, ctx: &egui::Context, top: bool) -> Option<screen_menu::Action> {
        if self.menu_since == self.frames {
            return None;
        }
        let locked = self.locked();
        let menu = self.menu.as_mut().filter(|menu| menu.top == top)?;
        let (close, command, hovered) = menu.draw(ctx, &self.s, locked);
        if !close && !locked {
            if let Some(id) = hovered {
                self.display_preview.hover(&id, &menu.screens);
            }
        }
        if close {
            self.menu = None;
        }
        command
    }
    fn set_bar_mode(&mut self, mode: usize) {
        if mode == 2 {
            self.edge_surface.hide();
        }
        self.s.bar_mode = mode;
        self.edge_until = (mode == 0).then(|| Instant::now() + Duration::from_millis(420));
        self.edge_dismissed = false;
        self.persist_settings();
        self.status = [
            "移到录制屏幕顶部可唤出控制栏",
            "顶部控制栏已固定",
            "顶部控制栏已隐藏",
        ][mode]
            .into();
    }
    fn choose_mode(&mut self, ctx: &egui::Context, action: screen_menu::Action) {
        use screen_menu::Action::*;
        match action {
            Bar(index) => self.set_bar_mode(index),
            Heading => {}
            _ if self.locked() => {
                self.status = "请先停止录制，再切换目标。当前录制未改变。".into();
            }
            Pick => self.begin_pick(ctx, picker::Pick::Area),
            Find => self.begin_pick(ctx, picker::Pick::Window),
            Crop(t) => self.begin_pick(ctx, picker::Pick::Part(t)),
            Window(t) => self.set_window(&t, None),
            WindowAudio => {
                self.s.window_audio = !self.s.window_audio;
                if self.s.window_audio {
                    self.s.sound = true;
                }
                self.status = if self.s.window_audio {
                    "固定窗口模式将只采集该应用的系统声音"
                } else {
                    "使用默认系统声音"
                }
                .into();
                self.persist_settings();
            }
            Full(name) => self.set_screen(name),
            Audio => self.choose_target(ctx, 4),
            Custom(follow) => {
                self.options(0);
                self.s.mode = 0;
                self.s.following = follow;
            }
            Rect(r) => {
                if let Ok(world) = desktop::screen("*") {
                    if r[2] > world[2] || r[3] > world[3] {
                        self.status = "尺寸大于当前桌面，请选择较小尺寸".into();
                        return;
                    }
                    self.set_area(picker::move_rect(r, [0, 0], world, false));
                }
            }
            Follow(size) => {
                self.s.mode = 0;
                self.s.following = true;
                self.s.follow_size = size;
                self.finish_target();
            }
        }
    }
    fn target_desc(&self) -> String {
        let r = match self.s.mode {
            0 if self.s.follows() => follow::area(self.s.follow_size),
            0 => Some(self.s.rect),
            1 => desktop::screen(&self.s.monitor).ok(),
            2 => self
                .s
                .window_id
                .and_then(desktop::client_rect)
                .and_then(|c| desktop::bounds(c, self.s.window_crop)),
            _ => None,
        };
        let Some([x, y, w, h]) = r else {
            return self.s.target();
        };
        let label = match self.s.mode {
            0 if self.s.follows() => "追随鼠标".into(),
            1 if self.s.monitor == "*" => "全部显示器".into(),
            2 => self.s.window.clone(),
            _ => self
                .monitors
                .iter()
                .position(|m| desktop::contains(m.rect, [x + w / 2, y + h / 2]))
                .map(|i| format!("显示器 {}", i + 1))
                .unwrap_or("屏幕".into()),
        };
        format!(
            "{w} × {h}   ·   ({x}, {y}) → ({}, {})   ·   {label}",
            x + w,
            y + h
        )
    }
    fn prepare_target(&mut self, ctx: &egui::Context, intent: Option<Intent>) -> bool {
        if self.s.mode == 0 && !self.s.follows() {
            let [x, y, w, h] = self.s.rect;
            if !desktop::monitors()
                .iter()
                .any(|m| selection_ui::intersect([x, y, w, h], m.rect))
                || desktop::screen("*")
                    .is_ok_and(|v| picker::drag_area([x, y], [x + w, y + h], v) != self.s.rect)
            {
                self.status = "原选区已超出桌面，请重新框选".into();
                if !self.locked() {
                    self.begin_pick(ctx, picker::Pick::Area);
                }
                return false;
            }
        }
        if self.s.mode != 2 {
            return true;
        }
        if let Err(error) = self.s.resolve_window() {
            self.status = error;
            if !self.locked() {
                self.after_pick = intent;
                self.begin_pick(ctx, picker::Pick::Window);
            }
            return false;
        }
        true
    }
}
fn open_file(p: &Path) {
    let _ = Command::new("explorer.exe").arg(p).spawn();
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(
            if self.shot.is_some() || self.picker.is_some() {
                16
            } else if self.rec.is_some() || self.repeat_at.is_some() {
                40
            } else {
                125
            },
        ));
        self.frames += 1;
        if ctx.input(|i| i.viewport().close_requested())
            && (self.rec.is_some() || self.photo.is_some() || self.file_job.is_some())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close(ctx);
        }
        self.select_region(ctx);
        self.poll(ctx);
        if self.picker.is_some() {
            return;
        }
        if self.tray_requested && self.tray_ok && ctx.input(|i| i.focused) {
            if let Some(binding) = &self.bindings {
                if shell::hide_to_tray(&binding.window) {
                    self.tray_requested = false;
                    self.in_tray = true;
                }
            }
        }
        self.update_meters(ctx);
        self.preview_requested = false;
        if self.shot.is_some() {
            for e in ctx.input(|i| i.events.clone()) {
                if let egui::Event::Screenshot { image, .. } = e {
                    let p = self.shot.as_ref().unwrap();
                    if let Some(d) = p.parent() {
                        let _ = fs::create_dir_all(d);
                    }
                    let bytes = image
                        .pixels
                        .iter()
                        .flat_map(|x| x.to_array())
                        .collect::<Vec<_>>();
                    let result = image::save_buffer(
                        p,
                        &bytes,
                        image.size[0] as u32,
                        image.size[1] as u32,
                        image::ColorType::Rgba8,
                    );
                    if result.is_ok() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
            if self.frames >= 24 && !self.shot_sent {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
                self.shot_sent = true;
            }
        }
        if self.preview_bar {
            self.full_screen_bar(ctx);
            return;
        }
        let pal = scheme(self.s.dark_ui);
        let was_top = self.s.top;
        let sort = self.sort;
        if self.compact {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(pal.panel))
                .show(ctx, |ui| self.toolbar(ui, true));
            return;
        }
        self.titlebar(ctx, pal);
        egui::TopBottomPanel::top("transport")
            .exact_height(106.)
            .frame(egui::Frame::none().fill(pal.card))
            .show(ctx, |ui| {
                if self.settings {
                    ui.disable();
                }
                self.toolbar(ui, false);
            });
        self.footer(ctx, pal);
        self.sidebar(ctx, pal);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(pal.bg)
                    .inner_margin(egui::Margin::symmetric(
                        if ctx.screen_rect().width() < 810. {
                            14.
                        } else {
                            24.
                        },
                        18.,
                    )),
            )
            .show(ctx, |ui| {
                if self.settings {
                    ui.disable();
                }
                egui::ScrollArea::vertical()
                    .id_salt(("body", self.page))
                    .show(ui, |ui| {
                        if self.page == 3 || self.page == 0 {
                            self.home(ui);
                        } else {
                            ui.add_enabled_ui(!self.locked() || matches!(self.page, 4 | 6), |ui| {
                                self.main_page(ui)
                            });
                        }
                    });
            });
        if let Some(action) = self.draw_modes(ctx, false) {
            self.choose_mode(ctx, action);
        }
        self.settings_window(ctx);
        // A clipped thumbnail or closed camera panel must not leave a device running.
        if !self.preview_requested {
            self.live.stop();
        }
        if !self.preview_requested || self.settings {
            self.large_preview = false;
        }
        self.preview_window(ctx);
        self.full_screen_bar(ctx);
        if self.locked()
            || self.photo.is_some()
            || self.shot.is_some()
            || self.picker.is_some()
            || self.closing
            || self.compact
            || ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.display_preview.clear();
        } else if let Err(e) = self.display_preview.update(Instant::now()) {
            self.display_preview.clear();
            self.status = format!("显示器红框预览失败，{e}");
        }
        self.capture_frame(ctx);
        if self.picker.is_none() && self.canvas.as_mut().is_some_and(|canvas| !canvas.show(ctx)) {
            self.canvas = None;
        }
        if was_top != self.s.top {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.s.top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
        }
        if sort != self.sort {
            self.sort_files();
        }
        paint_window_edge(ctx, pal);
    }
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0., 0., 0., 0.]
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_preview();
        if let Some(mut r) = self.rec.take() {
            r.action(Action::Stop);
            let _ = r.join();
        }
        if let Some(job) = self.file_job.take() {
            let _ = job.join();
        }
        if let Some(p) = self.photo.take() {
            let _ = p.join();
        }
        if self.shot.is_none() {
            if let Some(prev) = self.previous.take() {
                self.s = prev;
            }
            self.persist_settings();
        }
    }
}

fn smoke(pattern: bool, interrupt: bool) -> Result<PathBuf, String> {
    let s = Settings {
        out: if pattern {
            "shots/测试 O'Brien".into()
        } else {
            "shots/media".into()
        },
        mode: 0,
        rect: if pattern {
            [0, 0, 1728, 1080]
        } else {
            [0, 0, 640, 360]
        },
        size: "完整屏幕".into(),
        mic: pattern,
        pip: pattern,
        camera: if pattern {
            "Test camera".into()
        } else {
            String::new()
        },
        caption_on: pattern,
        caption: "Screen Studio  ·  测试 100%".into(),
        clicks: pattern,
        save_audio: pattern,
        ..Settings::default()
    };
    let mut r = Recorder::start(s, pattern)?;
    let mut previewed = [false; 2];
    let mut stage = 0;
    let start = Instant::now();
    let mut changed = start;
    while !r.done() {
        if r.update() {
            println!("{} {}", r.phase.label(), r.info);
            changed = Instant::now();
        }
        if pattern && r.phase == Phase::Recording && matches!(stage, 0 | 2) {
            if let Some(Ok(frame)) = r.frames.take() {
                // The small test camera is turquoise in the lower-right corner.
                let pixel = frame[(385, 222)];
                previewed[stage / 2] |= pixel.g() > 135 && pixel.r() < 75 && pixel.b() > 90;
            }
        }
        let dt = changed.elapsed().as_millis();
        match (stage, r.phase) {
            (0, Phase::Recording) if dt >= 2000 => {
                r.action(Action::Pause);
                stage = 1;
            }
            (1, Phase::Paused) if dt >= 400 => {
                r.action(Action::Resume);
                stage = 2;
            }
            (2, Phase::Recording) if dt >= 2000 => {
                r.action(if interrupt {
                    Action::TestInterrupt
                } else {
                    Action::Stop
                });
                stage = 3;
            }
            _ => {}
        }
        if start.elapsed() > Duration::from_secs(45) {
            r.action(Action::Stop);
            let _ = r.join();
            return Err("自检超时".into());
        }
        thread::sleep(Duration::from_millis(15));
    }
    let saved = r.join()?;
    if let Some(warning) = saved.warning {
        if !interrupt || !warning.contains("已恢复") {
            return Err(warning);
        }
    } else if interrupt {
        return Err("中断恢复测试未触发".into());
    }
    if pattern && !previewed.iter().all(|&ok| ok) {
        return Err(format!("自检未在两个片段收到画中画预览 {previewed:?}"));
    }
    if stage != 3 || !saved.path.is_file() {
        return Err("录制测试未完成".into());
    }
    Ok(saved.path)
}

fn desktop_handoff(args: &[String], inherited_outlook: bool) -> bool {
    // An ordinary double click has no arguments. A second launch always
    // carries DESKTOP_OPEN. Keep login, diagnostics and capture commands intact.
    args.len() == 1 && inherited_outlook
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if desktop_handoff(&args, outlook_context()) && shell::open_on_desktop().is_ok() {
        return Ok(());
    }
    let _engine = media::Engine::prepare()?;
    let pattern = args.iter().any(|a| a == "--self-test");
    if pattern || args.iter().any(|a| a == "--record-smoke") {
        let saved = smoke(pattern, false)?;
        println!("已保存 {}", saved.display());
        return Ok(());
    }
    let shot = args
        .windows(2)
        .find(|a| a[0] == "--screenshot")
        .map(|a| PathBuf::from(&a[1]));
    let mut v = egui::ViewportBuilder::default()
        .with_inner_size([928., 660.])
        .with_min_inner_size([860., 650.])
        .with_icon(egui::IconData {
            rgba: logo_pixels(128),
            width: 128,
            height: 128,
        })
        .with_decorations(false)
        .with_title("Screen Studio");
    if shot.is_some() {
        if args.iter().any(|x| x == "--ui-mini") {
            v = v
                .with_min_inner_size([540., 66.])
                .with_inner_size([590., 66.]);
        }
        if args.iter().any(|x| x == "--ui-min") {
            v = v.with_inner_size([860., 650.]);
        }
        if args.iter().any(|x| x == "--ui-wide") {
            v = v.with_inner_size([1366., 768.]);
        }
        v = v
            .with_active(false)
            .with_window_level(egui::WindowLevel::AlwaysOnBottom);
    }
    eframe::run_native(
        "Screen Studio",
        eframe::NativeOptions {
            viewport: v,
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(App::new(cc, shot)))),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_size_ignores_resolution_presets() {
        for (w, h, odd) in [(1919, 110, true), (1917, 122, true), (102, 1919, true), (1280, 720, false)] {
            let mut s = Settings { mode: 0, rect: [0, 0, w, h], following: false, size: "1080p".into(), ..Settings::default() };
            assert_eq!(s.selection_size(), Some([w, h]));
            assert_eq!(s.exact_odd_size(), odd);
            assert_eq!(s.video_size(), format!("{w} × {h}"));
            s.mode = 1;
            assert_eq!(s.selection_size(), None);
            s.mode = 2;
            s.window_crop = Some([5, 9, w, h]);
            assert_eq!(s.selection_size(), Some([w, h]));
        }
    }

    #[test]
    fn meter_reacts_to_quiet_speech_and_falls_back_to_silence() {
        assert_eq!(meter_level(0., 0., 0.033), 0.);
        let quiet = meter_level(0., 0.01, 0.033);
        let loud = meter_level(quiet, 0.4, 0.033);
        assert!(quiet > 0. && quiet < loud);
        assert_eq!(meter_level(0., 1.4, 0.033), 1.);
        assert!(meter_level(loud, 0., 0.033) < loud);
        assert_eq!(meter_level(loud, 0., 0.5), 0.);
        let s = Settings {
            mode: 2,
            window_audio: true,
            window_id: None,
            ..Settings::default()
        };
        assert!(s.audio_process().is_err());
    }
    #[test]
    fn capture_modes_keep_their_padding() {
        let row = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(860., 66.));
        for space in [274., 291., 320., 580.] {
            let slots = mode_slots(row, 136., space);
            assert!(slots[3].right() <= 136. + space);
            assert_eq!(slots[3].width() - slots[0].width(), 14.);
            assert!(slots.windows(2).all(|p| p[1].left() - p[0].right() == 4.));
        }
    }
    #[test]
    fn toolbar_tooltip_leaves_room_for_the_cursor() {
        let ctx = egui::Context::default();
        ctx.memory_mut(|m| m.set_everything_is_visible(true));
        let id = egui::Id::new("theme");
        let button = egui::Rect::from_min_size(egui::pos2(510., 7.), Vec2::new(34., 32.));
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(860., 650.),
                )),
                events: vec![egui::Event::PointerMoved(
                    button.center_bottom() - Vec2::new(0., 1.),
                )],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = hit(ui, button, id, "主题", true).tool_hint("切换为深色");
                    assert_eq!(response.rect, button);
                });
            });
        }
        let tip = ctx
            .memory(|m| m.area_rect(egui::containers::popup::tooltip_id(id, 0)))
            .unwrap();
        assert!(tip.top() >= button.bottom() + 24.);
    }
    #[test]
    fn toolbar_buttons_share_a_centerline() {
        let row = egui::Rect::from_min_size(egui::pos2(0., 112.), Vec2::new(860., 40.));
        for height in [16., 17., 20., 24., 28., 29., 30., 32.] {
            let cell = middle(row, 438., 34., height);
            assert_eq!(cell.center().y, row.center().y);
        }
    }
    #[test]
    fn text_and_record_button_keep_contrast_in_both_themes() {
        fn brightness(color: Color32) -> f32 {
            let [r, g, b, _] = color.to_array().map(|c| {
                let x = c as f32 / 255.;
                if x <= 0.04045 {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        }
        let contrast = |f: Color32, b: Color32| {
            let a = brightness(f);
            let b = brightness(b);
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for p in [DAY, NIGHT] {
            for bg in [p.bg, p.card, p.panel, p.title] {
                for fg in [p.text, p.muted, p.accent, p.positive, p.alert, p.danger] {
                    assert!(contrast(fg, bg) >= 4.5, "{:?} on {:?}", fg, bg);
                }
            }
            assert!(contrast(p.accent, p.selected) >= 4.5);
        }
        assert!(contrast(WHITE, RECORD) >= 4.5);
    }
    #[test]
    fn formats_and_legacy_config() {
        let s: Settings =
            serde_json::from_str(r#"{"mode":2,"window":"Slides","fps":24,"mic":true}"#).unwrap();
        assert!(s.out_dir().is_absolute());
        assert!(s.out_dir().ends_with("ScreenStudio"));
        assert_eq!(s.keys[0].label(), "F12");
        assert_eq!(s.keys[1].label(), "Shift+F12");
        assert!(s.mic);
        assert!(!s.overlay());
        assert!(!s.start_full);
        assert!(!s.repeat);
        assert_eq!(s.filename(0, "foo", "mp4"), "Capture foo.mp4");
        assert_eq!(safe_stem("..a/b:c*?"), "a_b_c__");
    }
    #[test]
    fn schedule_rolls_over() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 19)
            .unwrap()
            .and_hms_opt(17, 24, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .unwrap();
        assert_eq!(
            next_start(now, [17, 30]).unwrap() - now,
            chrono::Duration::minutes(6)
        );
        assert_eq!(
            next_start(now, [1, 24]).unwrap() - now,
            chrono::Duration::hours(8)
        );
    }
    #[test]
    fn output_subfolders_and_window_names() {
        let s = Settings {
            group: 2,
            naming: 1,
            window: "Notes: demo".into(),
            mode: 2,
            ..Default::default()
        };
        assert!(s.directory(0).ends_with("Videos"));
        assert!(s.directory(1).ends_with("Images"));
        assert_eq!(s.filename(1, "stamp", "png"), "Notes_ demo stamp.png");
    }
    #[test]
    fn independent_mouse_settings() {
        let s = Settings {
            mode: 2,
            window: "test".into(),
            cursor: true,
            photo_cursor: false,
            ..Default::default()
        };
        for screenshot in [true, false] {
            let mut c = Command::new("ffmpeg");
            media::Source::Gdi.input(&s, &mut c, screenshot).unwrap();
            let a: Vec<_> = c.get_args().map(|v| v.to_str().unwrap()).collect();
            assert!(a
                .windows(2)
                .any(|v| v == ["-draw_mouse", if screenshot { "0" } else { "1" }]));
        }
    }
    #[test]
    fn no_unintended_desktop_capture() {
        let mut s = Settings {
            mode: 2,
            ..Default::default()
        };
        for shot in [true, false] {
            let mut c = Command::new("ffmpeg");
            assert!(media::Source::Gdi.input(&s, &mut c, shot).is_err());
            assert_eq!(c.get_args().len(), 0);
        }
        s.window = "Test title".into();
        let mut c = Command::new("ffmpeg");
        media::Source::Gdi.input(&s, &mut c, true).unwrap();
        assert!(c.get_args().any(|a| a == "title=Test title"));
        assert!(!c.get_args().any(|a| a == "desktop"));
    }
    #[test]
    fn audio_only_requires_input() {
        let mut s = Settings {
            mode: 4,
            sound: false,
            mic: false,
            ..Default::default()
        };
        assert!(s.validate(false).is_err());
        s.mic = true;
        assert!(s.validate(false).is_ok());
        assert!(s.validate(true).is_err());
    }
    #[test]
    fn camera_rate_is_an_input_option() {
        let s = Settings {
            mode: 3,
            camera: "Test Camera".into(),
            fps: 60,
            ..Default::default()
        };
        let mut c = Command::new("ffmpeg");
        media::Source::Camera.input(&s, &mut c, false).unwrap();
        let args: Vec<_> = c.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.windows(3).any(|w| w == ["-framerate", "60", "-i"]));
    }

    #[test]
    fn only_interactive_outlook_launches_are_handed_to_the_desktop_once() {
        let exe = String::from("ScreenStudio.exe");
        assert!(!desktop_handoff(std::slice::from_ref(&exe), false));
        assert!(desktop_handoff(std::slice::from_ref(&exe), true));
        for flag in [
            shell::DESKTOP_OPEN,
            "--from-login",
            "--self-test",
            "--screenshot",
            "--record-smoke",
        ] {
            assert!(!desktop_handoff(&[exe.clone(), flag.into()], true));
        }
    }

    #[test]
    fn bar_popup_follows_the_button_and_closes_after_selection_or_escape() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        design_style(&ctx, DAY);
        ctx.set_theme(egui::Theme::Light);
        let popup = screen_menu::bar_popup_id();
        let row = egui::Rect::from_min_size(egui::pos2(0., 112.), Vec2::new(860., 40.));
        let button = middle(row, 374., 118., 29.);
        let step = |pos, click, escape| {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(860., 650.),
                )),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(pos));
            if click {
                for pressed in [true, false] {
                    input.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    });
                }
            }
            if escape {
                input.events.push(egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                });
            }
            let mut chosen = None;
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let res = hit(ui, button, egui::Id::new("control_options"), "控制栏", true);
                    chosen = screen_menu::bar_menu(ui, &res, 0);
                });
            });
            chosen
        };
        let at = button.center();
        step(at, false, false);
        for i in 0..3 {
            step(at, true, false);
            step(at, false, false);
            let rect = ctx.memory(|m| m.area_rect(popup)).unwrap();
            assert!((rect.right() - button.right()).abs() < 1.);
            assert!(rect.top() > button.bottom() && rect.top() < button.bottom() + 12.);
            let option = rect.center() + Vec2::new(0., (i as f32 - 1.) * 34.);
            step(option, false, false);
            assert_eq!(step(option, true, false), Some(i));
            assert!(!ctx.memory(|m| m.is_popup_open(popup)));
        }
        step(at, true, false);
        assert!(ctx.memory(|m| m.is_popup_open(popup)));
        step(at, false, true);
        assert!(!ctx.memory(|m| m.is_popup_open(popup)));
        step(at, true, false);
        step(egui::pos2(790., 480.), true, false);
        assert!(!ctx.memory(|m| m.is_popup_open(popup)));
    }

    #[test]
    fn screen_submenus_follow_hover_and_click_outside_closes() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        design_style(&ctx, DAY);
        ctx.set_theme(egui::Theme::Light);
        let mut menu = screen_menu::Menu {
            top: false,
            at: egui::pos2(18., 111.),
            branch: None,
            windows: vec![],
            screens: vec![],
            panels: [None; 2],
        };
        let settings = Settings::default();
        let step = |menu: &mut screen_menu::Menu, x, y, click| {
            let pos = egui::pos2(x, y);
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(860., 650.),
                )),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(pos));
            if click {
                for pressed in [true, false] {
                    input.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    });
                }
            }
            let mut result = None;
            let _ = ctx.run(input, |ctx| {
                result = Some(menu.draw(ctx, &settings, true));
            });
            result.unwrap()
        };
        menu.screens = vec![
            desktop::Monitor {
                name: "one".into(),
                rect: [0, 0, 1920, 1080],
                primary: true,
            },
            desktop::Monitor {
                name: "two".into(),
                rect: [1920, 0, 3072, 1920],
                primary: false,
            },
        ];
        step(&mut menu, 22., 134., false);
        step(&mut menu, 80., 211., false);
        assert_eq!(step(&mut menu, 275., 204., false).2.as_deref(), Some("*"));
        assert_eq!(step(&mut menu, 275., 231., false).2.as_deref(), Some(""));
        assert_eq!(step(&mut menu, 275., 258., false).2.as_deref(), Some("two"));
        assert!(step(&mut menu, 275., 285., false).2.is_none());
        for index in [1usize, 2, 3, 4] {
            let (closed, action, _) = step(&mut menu, 80., 131. + index as f32 * 40., false);
            assert!(!closed && action.is_none());
            assert_eq!(menu.branch, Some(index));
        }
        assert!(step(&mut menu, 80., 330., false).1.is_none());
        assert_eq!(menu.branch, None);
        assert!(step(&mut menu, 684., 426., true).0);
        assert!(matches!(
            step(&mut menu, 83., 175., true).1,
            Some(screen_menu::Action::Pick)
        ));
        assert!(matches!(
            step(&mut menu, 83., 251., true).1,
            Some(screen_menu::Action::Find)
        ));
        step(&mut menu, 83., 175., false);
        let (closed, chosen, _) = step(&mut menu, 278., 190., true);
        assert!(closed && matches!(chosen, Some(screen_menu::Action::Rect([_, _, 320, 240]))));
    }
    #[test]
    fn top_edge_respects_secondary_monitor_and_scale() {
        let monitor = [1920, 0, 3072, 1920];
        let bar = top_strip::rect(monitor, 2.5);
        assert_eq!(bar[0] + bar[2] / 2, 3455);
        assert!(top_strip::in_trigger(monitor, bar, [3456, 0]));
        assert!(!top_strip::in_trigger(monitor, bar, [960, 0]));
        assert!(!top_strip::in_trigger(monitor, bar, [3456, 55]));
    }
    #[test]
    fn history_and_cursor_crop_are_bounded() {
        let mut s = Settings::default();
        for n in 0..7 {
            s.remember([n, 23, 640, 360]);
        }
        s.remember([4, 23, 640, 360]);
        assert_eq!(s.history.len(), 5);
        assert_eq!(s.history[0][0], 4);
        assert_eq!(s.history.iter().filter(|r| r[0] == 4).count(), 1);
        let world = [-1920, 0, 4992, 1920];
        assert_eq!(
            follow::centered([-1920, 0], [1280, 720], world),
            [-1920, 0, 1280, 720]
        );
        assert_eq!(
            follow::centered([3070, 1915], [1280, 720], world),
            [1792, 1200, 1280, 720]
        );
        assert_eq!(
            follow::centered([1024, 700], [1280, 720], world),
            [384, 340, 1280, 720]
        );
    }

    #[test]
    fn window_stack_and_duplicate_titles() {
        let target = |hwnd, left| desktop::Target {
            id: desktop::WindowId { hwnd, pid: 5678 },
            title: "Slides".to_string(),
            outer: [left, 0, 300, 200],
            client: [left, 25, 300, 175],
        };
        let items = [target(2, 80), target(1, 0)];
        assert_eq!(picker::under(&items, [90, 45]).unwrap().id.hwnd, 2);
        assert_eq!(picker::under(&items, [50, 45]).unwrap().id.hwnd, 1);
        assert!(picker::under(&items, [380, 45]).is_none());
        assert!(desktop::matching(&items, "Slides").is_err());
        let mut s = Settings::default();
        s.choose_window(&items[1], Some([20, 25, 80, 60]));
        assert_eq!(s.window_id, Some(items[1].id));
        let saved: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(saved.window_id, None);
        assert_eq!(saved.window_crop, s.window_crop);
    }
    #[test]
    fn window_crop_follows_the_client_and_rejects_a_smaller_target() {
        let crop = Some([27, 42, 150, 80]);
        assert_eq!(
            desktop::bounds([-830, 31, 410, 200], crop),
            Some([-803, 73, 150, 80])
        );
        assert_eq!(
            desktop::bounds([100, 108, 410, 200], crop),
            Some([127, 150, 150, 80])
        );
        assert_eq!(desktop::bounds([100, 108, 120, 200], crop), None);
    }
    #[test]
    fn drag_in_both_directions_and_keep_the_bar_on_screen() {
        let screen = [-1920, 0, 1920, 1080];
        assert_eq!(
            picker::drag_area([-20, 171], [-1970, -80], screen),
            [-1920, 0, 1900, 171]
        );
        assert_eq!(
            picker::drag_area([-1970, -80], [-20, 171], screen),
            [-1920, 0, 1900, 171]
        );
        let r = picker::move_rect([-1600, 110, 320, 200], [1500, -300], screen, false);
        assert_eq!(r, [-320, 0, 320, 200]);
        assert_eq!(
            picker::move_rect(r, [100, -400], screen, true),
            [-320, 0, 320, 8]
        );
        let [x, y, w, h] = picker::bar_rect(r, screen, 1.25);
        assert!(x >= -1920 && x + w <= 0 && y >= 200 && y + h <= 1080);
    }

    #[test]
    fn border_never_covers_the_selected_pixels() {
        for area in [
            [0, 0, 320, 240],
            [-1900, 120, 640, 360],
            [2416, 344, 1080, 620],
            [0, 0, 8, 8],
        ] {
            for pad in [2, 3, 5] {
                for edge in selection_ui::strips(area, pad) {
                    assert!(!selection_ui::intersect(area, edge));
                    assert!(edge[2] == pad || edge[3] == pad);
                }
            }
        }
    }
    #[test]
    fn preset_uses_the_display_under_the_pointer_and_hints_do_not_spill() {
        let left = desktop::Monitor {
            name: "left".into(),
            rect: [-1920, -200, 1920, 1080],
            primary: false,
        };
        let main = desktop::Monitor {
            name: "main".into(),
            rect: [0, 0, 3072, 1920],
            primary: true,
        };
        let screen = left.rect;
        let r = picker::preset(
            [1280, 720],
            [-8, 5],
            &[left, main],
            [-1920, -200, 4992, 2120],
        );
        assert_eq!(r, [-1600, -20, 1280, 720]);
        for point in [[-1920, -200], [-1, 879], [-1780, 878]] {
            let [x, y, w, h] = selection_ui::tip_rect(point, screen, 2.5, 56);
            assert!(x >= -1920 && y >= -200 && x + w <= 0 && y + h <= 880);
        }
    }

    // A real GDI source test, restricted to the temporary window belonging to this fixture.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn selected_hwnd_survives_a_title_change() {
        use windows::{
            core::{w, HSTRING},
            Win32::UI::WindowsAndMessaging::*,
        };
        let test_name = "SCREEN_STUDIO_WINDOW_FIXTURE";
        if let Ok(tag) = std::env::var(test_name) {
            unsafe {
                let name = HSTRING::from(tag);
                let h = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    &name,
                    WS_POPUP | WS_VISIBLE | WS_CAPTION,
                    12,
                    12,
                    360,
                    220,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let start = Instant::now();
                let mut msg = MSG::default();
                while start.elapsed() < Duration::from_secs(12) {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_CLOSE {
                            let _ = DestroyWindow(h);
                            return;
                        }
                        if msg.message == WM_APP + 7 {
                            let label = w!("Screen Studio test target (renamed)");
                            DefWindowProcW(
                                h,
                                WM_SETTEXT,
                                windows::Win32::Foundation::WPARAM(0),
                                windows::Win32::Foundation::LPARAM(label.as_ptr() as isize),
                            );
                            continue;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    thread::sleep(Duration::from_millis(8));
                }
                let _ = DestroyWindow(h);
            }
            return;
        }
        let title = format!("Screen Studio test {}", std::process::id());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "tests::selected_hwnd_survives_a_title_change",
            ])
            .env(test_name, &title)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let target = loop {
            if let Some(t) = desktop::windows()
                .into_iter()
                .find(|t| t.id.pid == child.id() && t.title == title)
            {
                break t;
            }
            assert!(Instant::now() < deadline, "fixture did not open");
            thread::sleep(Duration::from_millis(30));
        };
        let mut s = Settings::default();
        s.choose_window(&target, Some([8, 8, 160, 90]));
        let hwnd = windows::Win32::Foundation::HWND(target.id.hwnd as *mut _);
        unsafe {
            PostMessageW(
                hwnd,
                WM_APP + 7,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            )
            .unwrap();
        }
        while desktop::title(target.id.hwnd) == title && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        s.resolve_window().unwrap();
        assert_ne!(s.window, title);
        let mut view = liveview::View::default();
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            view.update(&ctx, &s, None, false);
            if let Some(frame) = &view.primary.texture {
                assert_eq!(frame.size(), [160, 90]);
                break;
            }
            assert!(Instant::now() < deadline, "no cropped preview");
            thread::sleep(Duration::from_millis(20));
        }
        view.stop();
        assert!(view.primary.texture.is_none());
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin/ffmpeg.exe");
        for photo in [false, true] {
            let mut c = Command::new(&bin);
            c.creation_flags(0x08000000).args(["-v", "error"]);
            media::Source::Gdi.input(&s, &mut c, photo).unwrap();
            assert!(c
                .get_args()
                .any(|a| a.to_string_lossy() == format!("hwnd={}", target.id.hwnd)));
            let pixels = media::run(c.args([
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ]))
            .unwrap();
            assert_eq!(pixels.len(), 160 * 90 * 3);
        }
        unsafe {
            PostMessageW(
                hwnd,
                WM_CLOSE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            )
            .unwrap();
        }
        assert!(child.wait().unwrap().success());
        assert!(s.resolve_window().is_err());
        assert!(s.validate(true).is_err());
    }
    #[test]
    fn recover_interrupted_recording() {
        let _engine = media::Engine::prepare().unwrap();
        let path = smoke(true, true).unwrap();
        println!("恢复文件 {}", path.display());
        assert!(fs::metadata(path.with_extension("wav")).unwrap().len() > 4096);
        assert!(fs::metadata(path).unwrap().len() > 4096);
    }
}
