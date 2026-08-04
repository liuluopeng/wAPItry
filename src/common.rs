// 共享的窗口 / GDI 画布 / 涂鸦逻辑

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const INK: COLORREF = COLORREF(0x00_00_00_00); // 线颜色

// ── 内存位图画布 ──

pub struct Canvas {
    hwnd: HWND,
    hdc: HDC,
    hbmp: HBITMAP,
    old: HGDIOBJ,
    pub w: i32,
    pub h: i32,
}

impl Canvas {
    pub fn create(hwnd: HWND, w: i32, h: i32) -> Self {
        unsafe {
            let wdc = GetDC(Some(hwnd));
            let hdc = CreateCompatibleDC(Some(wdc));
            let hbmp = CreateCompatibleBitmap(wdc, w.max(1), h.max(1));
            let old = SelectObject(hdc, hbmp.into());
            let _ = ReleaseDC(Some(hwnd), wdc);

            let mut c = Canvas { hwnd, hdc, hbmp, old, w: w.max(1), h: h.max(1) };
            c.clear_inner();
            c
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        unsafe {
            if w == self.w && h == self.h {
                return;
            }
            let wdc = GetDC(Some(self.hwnd));
            let hbmp = CreateCompatibleBitmap(wdc, w.max(1), h.max(1));
            let _ = ReleaseDC(Some(self.hwnd), wdc);
            let _ = SelectObject(self.hdc, hbmp.into());
            let _ = DeleteObject(self.hbmp.into());
            self.hbmp = hbmp;
            self.w = w.max(1);
            self.h = h.max(1);
            self.clear_inner();
        }
    }

    fn clear_inner(&mut self) {
        unsafe {
            let brush = CreateSolidBrush(COLORREF(0x00_FF_FF_FF));
            let r = RECT { left: 0, top: 0, right: self.w, bottom: self.h };
            let _ = FillRect(self.hdc, &r, brush);
            let _ = DeleteObject(brush.into());
        }
    }

    pub fn clear(&mut self) {
        self.clear_inner();
        self.present();
    }

    pub fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32, color: COLORREF) {
        unsafe {
            let pen = CreatePen(PS_SOLID, width.max(1), color);
            let old_pen = SelectObject(self.hdc, pen.into());
            let _ = MoveToEx(self.hdc, x0, y0, None);
            let _ = LineTo(self.hdc, x1, y1);
            let _ = SelectObject(self.hdc, old_pen);
            let _ = DeleteObject(pen.into());
        }
    }

    pub fn present(&self) {
        unsafe {
            let wdc = GetDC(Some(self.hwnd));
            let _ = BitBlt(wdc, 0, 0, self.w, self.h, Some(self.hdc), 0, 0, SRCCOPY);
            let _ = ReleaseDC(Some(self.hwnd), wdc);
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.hdc, self.old);
            let _ = DeleteObject(self.hbmp.into());
            let _ = DeleteDC(self.hdc);
        }
    }
}

// ── App：涂鸦状态 ──

pub struct App {
    pub hwnd: HWND,
    pub canvas: Option<Canvas>,
    pub last: Option<(i32, i32)>,
    last_title_pressure: f32,
}

impl App {
    pub fn new(hwnd: HWND) -> Self {
        let (w, h) = client_size(hwnd);
        Self { hwnd, canvas: Some(Canvas::create(hwnd, w, h)), last: None, last_title_pressure: -1.0 }
    }

    /// 笔事件：down=true 时从 last 到 (x,y) 画一条宽度随压力的线
    pub fn pen(&mut self, x: i32, y: i32, pressure: f32, down: bool) {
        if !down {
            self.last = None;
            return;
        }
        if let Some(c) = &mut self.canvas {
            let p = pressure.clamp(0.0, 1.0);
            // 平方曲线：轻压明显更细，重压明显更粗（与 glaspen2 一致）
            let width = (1.0 + p * p * 13.0) as i32;
            if let Some((lx, ly)) = self.last {
                c.draw_line(lx, ly, x, y, width, INK);
                c.present();
            }
        }
        self.last = Some((x, y));
    }

    pub fn clear(&mut self) {
        self.last = None;
        if let Some(c) = &mut self.canvas {
            c.clear();
        }
    }

    /// 节流更新标题栏（压力变化不大时不刷新）
    pub fn update_title(&mut self, pressure: f32) {
        if (pressure - self.last_title_pressure).abs() < 0.01 {
            return;
        }
        self.last_title_pressure = pressure;
        set_title(self.hwnd, &format!("压力 = {:.3}    | C 清屏   Esc 退出", pressure));
    }
}

// ── 窗口基础设施 ──

pub fn client_size(hwnd: HWND) -> (i32, i32) {
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        (r.right - r.left, r.bottom - r.top)
    }
}

pub fn set_title(hwnd: HWND, text: &str) {
    unsafe {
        let s = HSTRING::from(text);
        let _ = SetWindowTextW(hwnd, &s);
    }
}

/// 注册窗口类；类名字符串被泄漏以保持静态有效
pub fn register_window_class(class_name: &str, wndproc: WNDPROC) -> PCWSTR {
    unsafe {
        let name: &'static HSTRING = Box::leak(Box::new(HSTRING::from(class_name)));
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: wndproc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: HICON::default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: PCWSTR(name.as_ptr()),
        };
        let _ = RegisterClassW(&wc);
        PCWSTR(name.as_ptr())
    }
}

pub fn create_window(class: PCWSTR, title: &str) -> HWND {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let t = HSTRING::from(title);
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            &t,
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            900,
            650,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("CreateWindowExW failed")
    }
}

pub fn run_loop() {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}

/// 通用消息处理（返回 None 表示调用方应转给 DefWindowProcW）
pub fn default_wndproc(
    app: Option<&mut App>,
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
) -> Option<LRESULT> {
    unsafe {
        match msg {
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_PAINT => {
                if let Some(a) = app {
                    if let Some(c) = &a.canvas {
                        c.present();
                    }
                }
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                return Some(LRESULT(0));
            }
            WM_SIZE => {
                if let Some(a) = app {
                    let (w, h) = client_size(hwnd);
                    if let Some(c) = &mut a.canvas {
                        c.resize(w, h);
                    } else {
                        a.canvas = Some(Canvas::create(hwnd, w, h));
                    }
                }
                return Some(LRESULT(0));
            }
            WM_KEYDOWN => {
                let key = wparam.0 as u16;
                if key == VK_ESCAPE.0 as u16 {
                    let _ = DestroyWindow(hwnd);
                    return Some(LRESULT(0));
                }
                if key == b'C' as u16 {
                    if let Some(a) = app {
                        a.clear();
                    }
                    return Some(LRESULT(0));
                }
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return Some(LRESULT(0));
            }
            _ => {}
        }
        None
    }
}

/// 从 lParam 提取客户区坐标（低 16 位 x，高 16 位 y）
#[allow(dead_code)]
pub fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let v = lparam.0;
    ((v & 0xFFFF) as i16 as i32, ((v >> 16) & 0xFFFF) as i16 as i32)
}
