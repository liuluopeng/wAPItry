// 共享的窗口 / GDI 画布 / 涂鸦逻辑

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, SetDllDirectoryW};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::*;

#[allow(dead_code)]
pub const INK: COLORREF = COLORREF(0x00_00_00_00); // 线颜色（纯黑，配合白底 COLORKEY 透明）
#[allow(dead_code)]
pub const HWND_TOPMOST: HWND = HWND(-1isize as *mut core::ffi::c_void);

// ── 内存位图画布 ──

#[allow(dead_code)]
pub struct Canvas {
    hwnd: HWND,
    hdc: HDC,
    hbmp: HBITMAP,
    old: HGDIOBJ,
    pub w: i32,
    pub h: i32,
}

#[allow(dead_code)]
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

// ── Cairo 渲染器（动态加载 libcairo-2.dll，画到 32bit BGRA DIB 内存）──
// cairo 的 CAIRO_FORMAT_ARGB32 内存布局与 32bit DIB 一致（B,G,R,A 小端），
// 可直接把 cairo surface 绑定到 OverlayCanvas 的像素缓冲，无需拷贝。

use libloading::{Library, Symbol};

#[allow(dead_code)]
pub struct CairoRenderer {
    _lib: Library,
    surface: *mut core::ffi::c_void,
    cr: *mut core::ffi::c_void,
    set_source_rgba: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64, f64, f64),
    set_line_width: unsafe extern "C" fn(*mut core::ffi::c_void, f64),
    move_to: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64),
    line_to: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64),
    stroke: unsafe extern "C" fn(*mut core::ffi::c_void),
    flush: unsafe extern "C" fn(*mut core::ffi::c_void),
    new_path: unsafe extern "C" fn(*mut core::ffi::c_void),
    fill: unsafe extern "C" fn(*mut core::ffi::c_void),
    arc: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64, f64, f64, f64),
}

#[allow(dead_code)]
impl CairoRenderer {
    /// 加载 cairo DLL 并绑定到像素缓冲（失败返回 None，调用方回退自绘）
    pub fn load(bits: *mut u8, w: i32, h: i32) -> Option<Self> {
        unsafe {
            // 候选目录：优先 Rnote 自带 GTK runtime（依赖 DLL 齐全），其次 MSYS2
            let candidates = [
                "C:\\Program Files\\Rnote\\bin",
                "C:\\msys64\\mingw64\\bin",
            ];
            let mut lib: Option<Library> = None;
            let mut lib_path: Option<std::path::PathBuf> = None;
            for dir in candidates {
                let dll = format!("{}\\libcairo-2.dll", dir);
                if std::path::Path::new(&dll).exists() {
                    // 让 cairo 的依赖 DLL（glib/pixman/freetype...）也能被解析
                    let wide: Vec<u16> = dir.encode_utf16().chain(std::iter::once(0)).collect();
                    let _ = SetDllDirectoryW(PCWSTR(wide.as_ptr()));
                    let l = Library::new(&dll);
                    if let Ok(l) = l {
                        lib = Some(l);
                        lib_path = Some(std::path::PathBuf::from(&dll));
                        break;
                    }
                }
            }
            let lib = match lib {
                Some(l) => l,
                None => {
                    let l = Library::new("libcairo-2.dll").ok()?;
                    lib_path = None;
                    l
                }
            };
            let path = lib_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| "libcairo-2.dll".to_string());

            // 获取函数指针（Symbol 解引用拷贝），不绑定生命周期
            unsafe fn sym<T: Copy>(lib: &Library, name: &[u8]) -> Option<T> {
                let s: Symbol<T> = lib.get(name).ok()?;
                Some(*s)
            }

            let create_surface: unsafe extern "C" fn(*mut u8, i32, i32, i32, i32) -> *mut core::ffi::c_void =
                sym(&lib, b"cairo_image_surface_create_for_data")?;
            let cairo_create: unsafe extern "C" fn(*mut core::ffi::c_void) -> *mut core::ffi::c_void =
                sym(&lib, b"cairo_create")?;
            let set_source_rgba: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64, f64, f64) =
                sym(&lib, b"cairo_set_source_rgba")?;
            let set_line_width: unsafe extern "C" fn(*mut core::ffi::c_void, f64) =
                sym(&lib, b"cairo_set_line_width")?;
            let set_line_cap: unsafe extern "C" fn(*mut core::ffi::c_void, i32) =
                sym(&lib, b"cairo_set_line_cap")?;
            let set_line_join: unsafe extern "C" fn(*mut core::ffi::c_void, i32) =
                sym(&lib, b"cairo_set_line_join")?;
            let move_to: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64) =
                sym(&lib, b"cairo_move_to")?;
            let line_to: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64) =
                sym(&lib, b"cairo_line_to")?;
            let stroke: unsafe extern "C" fn(*mut core::ffi::c_void) =
                sym(&lib, b"cairo_stroke")?;
            let flush: unsafe extern "C" fn(*mut core::ffi::c_void) =
                sym(&lib, b"cairo_surface_flush")?;
            let new_path: unsafe extern "C" fn(*mut core::ffi::c_void) =
                sym(&lib, b"cairo_new_path")?;
            let fill: unsafe extern "C" fn(*mut core::ffi::c_void) =
                sym(&lib, b"cairo_fill")?;
            let arc: unsafe extern "C" fn(*mut core::ffi::c_void, f64, f64, f64, f64, f64) =
                sym(&lib, b"cairo_arc")?;

            // CAIRO_FORMAT_ARGB32 = 0
            let surface = create_surface(bits, 0, w, h, w * 4);
            if surface.is_null() {
                return None;
            }
            let cr = cairo_create(surface);
            if cr.is_null() {
                let surface_destroy: unsafe extern "C" fn(*mut core::ffi::c_void) =
                    sym(&lib, b"cairo_surface_destroy").unwrap();
                surface_destroy(surface);
                return None;
            }
            // 圆头线帽/连接 + 黑色不透明（预乘 alpha 下黑色即本身）
            let _ = (set_line_cap)(cr, 1); // CAIRO_LINE_CAP_ROUND
            let _ = (set_line_join)(cr, 2); // CAIRO_LINE_JOIN_ROUND
            let _ = (set_source_rgba)(cr, 0.0, 0.0, 0.0, 1.0);

            println!("cairo 已加载: {}", path);
            Some(Self {
                _lib: lib,
                surface,
                cr,
                set_source_rgba,
                set_line_width,
                move_to,
                line_to,
                stroke,
                flush,
                new_path,
                fill,
                arc,
            })
        }
    }

    /// 画一条抗锯齿线段（圆头），随后 flush 写回像素缓冲
    pub fn stroke_line(&self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32) {
        unsafe {
            let _ = (self.set_source_rgba)(self.cr, 0.0, 0.0, 0.0, 1.0);
            let _ = (self.set_line_width)(self.cr, width.max(0.5) as f64);
            let _ = (self.move_to)(self.cr, x0 as f64, y0 as f64);
            let _ = (self.line_to)(self.cr, x1 as f64, y1 as f64);
            let _ = (self.stroke)(self.cr);
        }
    }

    /// 填充闭合轮廓多边形（rnote 同款可变宽度笔迹渲染），抗锯齿
    pub fn fill_outline(&self, outline: &[(f32, f32)], color: (u8, u8, u8)) {
        unsafe {
            let _ = (self.set_source_rgba)(
                self.cr,
                color.0 as f64 / 255.0,
                color.1 as f64 / 255.0,
                color.2 as f64 / 255.0,
                1.0,
            );
            let _ = (self.new_path)(self.cr);
            if let Some(p0) = outline.first() {
                let _ = (self.move_to)(self.cr, p0.0 as f64, p0.1 as f64);
                for p in outline.iter().skip(1) {
                    let _ = (self.line_to)(self.cr, p.0 as f64, p.1 as f64);
                }
                // cairo_fill 会隐式闭合路径
                let _ = (self.fill)(self.cr);
            }
        }
    }

    /// 填充实心圆（笔迹端点圆帽）
    pub fn fill_circle(&self, cx: f32, cy: f32, radius: f32, color: (u8, u8, u8)) {
        unsafe {
            let _ = (self.set_source_rgba)(
                self.cr,
                color.0 as f64 / 255.0,
                color.1 as f64 / 255.0,
                color.2 as f64 / 255.0,
                1.0,
            );
            let _ = (self.new_path)(self.cr);
            let _ = (self.arc)(self.cr, cx as f64, cy as f64, radius.max(0.0) as f64, 0.0, 6.283185307179586);
            let _ = (self.fill)(self.cr);
        }
    }

    /// 把 cairo 的绘制结果写回 DIB 内存
    pub fn flush(&self) {
        unsafe {
            let _ = (self.flush)(self.surface);
        }
    }
}

impl Drop for CairoRenderer {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.flush)(self.surface);
            let destroy: unsafe extern "C" fn(*mut core::ffi::c_void) =
                *self._lib.get(b"cairo_destroy").unwrap();
            let surface_destroy: unsafe extern "C" fn(*mut core::ffi::c_void) =
                *self._lib.get(b"cairo_surface_destroy").unwrap();
            destroy(self.cr);
            surface_destroy(self.surface);
        }
    }
}

// ── 全屏透明 overlay 画布（UpdateLayeredWindow + 32bit BGRA DIB）──
// 笔迹像素 alpha=255 黑色，其余 alpha=0 全透明；整窗可命中（hit test），
// 拦截笔/鼠标事件，下层 app 不会收到点击/选中。

#[allow(dead_code)]
pub struct OverlayCanvas {
    hwnd: HWND,
    dib_dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    screen_dc: HDC,
    pub w: i32,
    pub h: i32,
    pos: POINT,
    cairo: Option<CairoRenderer>,
    /// 笔迹颜色 (R, G, B)
    pub color: (u8, u8, u8),
}

#[allow(dead_code)]
impl OverlayCanvas {
    pub fn create(hwnd: HWND) -> Self {
        unsafe {
            let (w, h) = client_size(hwnd);
            let wdc = GetDC(Some(hwnd));
            let dib_dc = CreateCompatibleDC(Some(wdc));
            let _ = ReleaseDC(Some(hwnd), wdc);

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w.max(1);
            bmi.bmiHeader.biHeight = -h.max(1); // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;

            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(
                Some(dib_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .expect("CreateDIBSection failed");
            let old = SelectObject(dib_dc, dib.into());

            // 初始全透明（alpha=0）
            let n = (w.max(1) as usize) * (h.max(1) as usize) * 4;
            std::slice::from_raw_parts_mut(bits as *mut u8, n).fill(0);

            let screen_dc = GetDC(None);
            let pos = POINT {
                x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            };
            // 加载 cairo（画到同一像素缓冲），失败则回退自绘
            let cairo = CairoRenderer::load(bits as *mut u8, w.max(1), h.max(1));
            Self { hwnd, dib_dc, dib, old, bits: bits as *mut u8, screen_dc, w: w.max(1), h: h.max(1), pos, cairo, color: (0, 0, 0) }
        }
    }

    /// 在 (cx,cy) 画一个实心圆（线宽效果），写入像素并带 alpha
    fn fill_circle(&self, cx: i32, cy: i32, r: i32) {
        unsafe {
            let w = self.w;
            let h = self.h;
            let bits = self.bits;
            for dy in -r..=r {
                for dx in -r..=r {
                    if dx * dx + dy * dy <= r * r {
                        let x = cx + dx;
                        let y = cy + dy;
                        if x >= 0 && y >= 0 && x < w && y < h {
                            let i = ((y as usize) * (w as usize) + x as usize) * 4;
                            *bits.add(i) = 0x00; // B
                            *bits.add(i + 1) = 0x00; // G
                            *bits.add(i + 2) = 0x00; // R
                            *bits.add(i + 3) = 0xFF; // A
                        }
                    }
                }
            }
        }
    }

    /// 填充闭合轮廓多边形（cairo 抗锯齿，rnote 同款可变宽度笔迹）
    pub fn fill_outline(&mut self, outline: &[(f32, f32)]) -> RECT {
        let mut left = f32::MAX;
        let mut top = f32::MAX;
        let mut right = f32::MIN;
        let mut bottom = f32::MIN;
        for p in outline {
            left = left.min(p.0);
            top = top.min(p.1);
            right = right.max(p.0);
            bottom = bottom.max(p.1);
        }
        let rect = RECT {
            left: (left as i32 - 1).max(0),
            top: (top as i32 - 1).max(0),
            right: (right as i32 + 2).min(self.w),
            bottom: (bottom as i32 + 2).min(self.h),
        };
        if let Some(c) = &self.cairo {
            c.fill_outline(outline, self.color);
            c.flush();
            return rect;
        }
        // fallback：轮廓边逐段软线（近似）
        if outline.len() >= 2 {
            for w in outline.windows(2) {
                let _ = self.draw_soft_line(w[0].0, w[0].1, w[1].0, w[1].1, 0.5);
            }
        }
        rect
    }

    /// 填充实心圆点（笔迹端点圆帽）
    pub fn fill_dot(&mut self, cx: f32, cy: f32, r: f32) -> RECT {
        if let Some(c) = &self.cairo {
            c.fill_circle(cx, cy, r, self.color);
            c.flush();
        } else {
            let ri = r.ceil() as i32;
            let mut dirty = RECT {
                left: (cx as i32 - ri - 1).max(0),
                top: (cy as i32 - ri - 1).max(0),
                right: (cx as i32 + ri + 2).min(self.w),
                bottom: (cy as i32 + ri + 2).min(self.h),
            };
            let _ = self.draw_soft_line(cx, cy, cx, cy, r.max(0.5));
            dirty.left = dirty.left.min((cx as i32 - 1).max(0));
            dirty.top = dirty.top.min((cy as i32 - 1).max(0));
            dirty.right = dirty.right.max((cx as i32 + 2).min(self.w));
            dirty.bottom = dirty.bottom.max((cy as i32 + 2).min(self.h));
            return dirty;
        }
        RECT {
            left: (cx as i32 - r.ceil() as i32 - 1).max(0),
            top: (cy as i32 - r.ceil() as i32 - 1).max(0),
            right: (cx as i32 + r.ceil() as i32 + 2).min(self.w),
            bottom: (cy as i32 + r.ceil() as i32 + 2).min(self.h),
        }
    }

    /// 像素级画线（黑色不透明），返回脏矩形
    pub fn draw_line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32) -> RECT {
        let r = (width.max(1) / 2).max(1);
        let steps = ((x1 - x0).abs().max((y1 - y0).abs()) as i64).max(1) as i32;
        for t in 0..=steps {
            let x = x0 + (x1 - x0) * t / steps;
            let y = y0 + (y1 - y0) * t / steps;
            self.fill_circle(x, y, r);
        }
        RECT {
            left: x0.min(x1) - r - 1,
            top: y0.min(y1) - r - 1,
            right: x0.max(x1) + r + 2,
            bottom: y0.max(y1) + r + 2,
        }
    }

    /// 软边线段（抗锯齿）：优先 cairo 渲染（C 库高质量抗锯齿笔触），
    /// 回退自绘（线宽内实心 + 边缘 1px 线性渐变）。重叠取 max。返回脏矩形。
    pub fn draw_soft_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> RECT {
        let pad = r.ceil() as i32 + 1;
        let left = (x0.min(x1) as i32 - pad).max(0);
        let top = (y0.min(y1) as i32 - pad).max(0);
        let right = (x0.max(x1) as i32 + pad + 1).min(self.w);
        let bottom = (y0.max(y1) as i32 + pad + 1).min(self.h);

        if let Some(c) = &self.cairo {
            c.stroke_line(x0, y0, x1, y1, r * 2.0);
            return RECT { left, top, right, bottom };
        }

        let dx = x1 - x0;
        let dy = y1 - y0;
        let l2 = dx * dx + dy * dy;
        let (cx0, cy0, cx1, cy1) = if l2 < 1e-6 {
            (x0, y0, x0, y0)
        } else {
            (x0, y0, x1, y1)
        };
        let l2 = if l2 < 1e-6 { 1.0 } else { l2 };
        let inv_l2 = 1.0 / l2;
        let edge = r + 0.5; // 实心半径 + 0.5px 抗锯齿边

        unsafe {
            let bits = self.bits;
            let w = self.w;
            for py in top..bottom {
                for px in left..right {
                    let fx = px as f32;
                    let fy = py as f32;
                    let t = ((fx - cx0) * (cx1 - cx0) + (fy - cy0) * (cy1 - cy0)) * inv_l2;
                    let t = if t < 0.0 { 0.0 } else if t > 1.0 { 1.0 } else { t };
                    let nx = cx0 + t * (cx1 - cx0);
                    let ny = cy0 + t * (cy1 - cy0);
                    let d2 = (fx - nx) * (fx - nx) + (fy - ny) * (fy - ny);
                    let d = d2.sqrt();
                    let cov = edge - d;
                    if cov > 0.0 {
                        let a = if cov >= 1.0 { 255 } else { (cov * 255.0) as u8 };
                        let i = ((py as usize) * (w as usize) + px as usize) * 4;
                        let cur = *bits.add(i + 3);
                        if a > cur {
                            *bits.add(i) = 0x00;
                            *bits.add(i + 1) = 0x00;
                            *bits.add(i + 2) = 0x00;
                            *bits.add(i + 3) = a;
                        }
                    }
                }
            }
        }

        RECT { left, top, right, bottom }
    }

    /// 把脏矩形合成到屏幕（ULW）
    pub fn present_rect(&self, dirty: &RECT) {
        unsafe {
            let blend = BLENDFUNCTION {
                BlendOp: 0, // AC_SRC_OVER
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: 1, // AC_SRC_ALPHA
            };
            let size = SIZE { cx: self.w, cy: self.h };
            let src = POINT { x: 0, y: 0 };
            let info = UPDATELAYEREDWINDOWINFO {
                cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                hdcDst: self.screen_dc,
                pptDst: &self.pos,
                psize: &size,
                hdcSrc: self.dib_dc,
                pptSrc: &src,
                crKey: COLORREF(0),
                pblend: &blend,
                dwFlags: ULW_ALPHA,
                prcDirty: dirty,
            };
            let _ = UpdateLayeredWindowIndirect(self.hwnd, &info);
        }
    }

    /// 全屏刷新（清屏后用）
    pub fn present_all(&self) {
        let dirty = RECT { left: 0, top: 0, right: self.w, bottom: self.h };
        self.present_rect(&dirty);
    }

    pub fn clear(&mut self) {
        unsafe {
            let n = (self.w as usize) * (self.h as usize) * 4;
            std::slice::from_raw_parts_mut(self.bits, n).fill(0);
        }
        self.present_all();
    }

    /// 设置背景像素 alpha（只改完全透明的像素，保留笔迹及其软边抗锯齿像素）：
    ///  a=0  → 整窗真正透明，系统视为不可见，输入穿透到下层
    ///  a>=2 → 肉眼几乎不可见，但窗口可命中，拦截笔/鼠标输入
    pub fn set_bg_alpha(&mut self, a: u8) {
        unsafe {
            let n = (self.w as usize) * (self.h as usize);
            let p = self.bits;
            for i in 0..n {
                let off = i * 4;
                if *p.add(off + 3) == 0 {
                    *p.add(off + 3) = a;
                }
            }
        }
        self.present_all();
    }
}

impl Drop for OverlayCanvas {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dib_dc, self.old);
            let _ = DeleteObject(self.dib.into());
            let _ = DeleteDC(self.dib_dc);
            let _ = ReleaseDC(None, self.screen_dc);
        }
    }
}
// ── App：涂鸦状态 ──

#[allow(dead_code)]
pub struct App {
    pub hwnd: HWND,
    pub canvas: Option<Canvas>,
    pub last: Option<(i32, i32)>,
    last_title_pressure: f32,
}

#[allow(dead_code)]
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
            // 平方曲线：轻压明显更细，重压明显更粗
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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

/// 全屏透明置顶 overlay 窗口：
///  - 覆盖整个虚拟屏幕（多显示器），WS_EX_LAYERED + COLORKEY 白色变透明
///  - WS_EX_TOPMOST 始终最顶，拦截笔/鼠标事件，下层 app 不会收到点击
#[allow(dead_code)]
pub fn create_overlay_window(class: PCWSTR) -> HWND {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let cx = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let cy = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class,
            PCWSTR::null(),
            WS_POPUP,
            x,
            y,
            cx,
            cy,
            None,
            None,
            Some(hinst),
            None,
        )
        .expect("CreateWindowExW failed");
        // 不用 SetLayeredWindowAttributes(COLORKEY 会让透明区域 hit-test 透明而穿透)，
        // 内容由 OverlayCanvas 用 UpdateLayeredWindow(带 alpha) 合成，整窗可命中拦截输入。
        // 置顶 + 定位到虚拟屏幕
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            cx,
            cy,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        hwnd
    }
}

/// 设置窗口是否拦截输入（WS_EX_TRANSPARENT = 穿透点击到下层）
#[allow(dead_code)]
pub fn set_input_blocking(hwnd: HWND, blocking: bool) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let transparent = if blocking { 0 } else { WS_EX_TRANSPARENT.0 as isize };
        let new_style = (style & !(WS_EX_TRANSPARENT.0 as isize)) | transparent;
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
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
#[allow(dead_code)]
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

