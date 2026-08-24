// 全屏透明涂鸦 overlay【修复调试版】（基于 raw_input_trans_draw.rs）：
// 与原版的唯一区别 —— 坐标归一化不再写死量程：
//  - 背景：驱动更新后系统多出虚拟数位板(VID_00FF/BACC)，笔事件改道到它那里，
//    坐标系从 XP-Pen 的 25400x15875 变成全屏归一化的 32767x32767，
//    写死量程导致笔迹越往右下偏得越多（WM_POINTER 不受影响）
//  - 修复：按 hDevice 缓存 preparsed data，从 HID value caps 动态读
//    GX/GY/压力的 LogicalMax 归一化；物理板/虚拟板各用各的量程，来源再切换也不怕
//  - 已用 raw_hid_debug 验证：与 WM_POINTER 对照偏差 ≤7px
// 其余（ULW 合成 / ink-stroke-modeler / 拦截穿透切换）与原版一致。
// 控制台：首次见到设备时打印其量程来源；每次落笔打印一行换算结果。

#![allow(unsafe_op_in_unsafe_fn)]

#[path = "../common.rs"]
mod common;

use common::*;
use ink_stroke_modeler_rs::{ModelerInput, ModelerInputEventType, ModelerParams, StrokeModeler};
use std::collections::HashMap;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Instant;
use windows::core::*;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_INPUT: u32 = 0x00FF;
const TIMER_UNBLOCK: usize = 1;
const UNBLOCK_DELAY_MS: u32 = 500;
// 近透明底色 alpha=2（0.01*255）：肉眼不可见，但窗口可命中/可收指针消息
const BG_BLOCK: u8 = 2;

// caps 不可用时的回退量程（XP-Pen 物理板历史值）
const FALLBACK_MAX_X: f64 = 25400.0;
const FALLBACK_MAX_Y: f64 = 15875.0;
const FALLBACK_MAX_P: f64 = 16383.0;

struct OverlayState {
    canvas: OverlayCanvas,
    /// 当前笔的曲线点列（像素坐标 + 半径），用于轮廓填充
    pen_path: Vec<(f32, f32, f32)>,
    /// ink-stroke-modeler（位置/压力平滑 + 120Hz 重采样）
    stroke_modeler: StrokeModeler,
    start_time: Instant,
    /// 当前是否处于笔画中（首事件必须发 Down）
    in_stroke: bool,
}

static STATE: AtomicPtr<OverlayState> = AtomicPtr::new(std::ptr::null_mut());

/// 线宽半径（线性压力映射）：0.75 + p*1.75（直径 1.5..5px）
fn width_r(p: f32) -> f32 {
    0.75 + p.clamp(0.0, 1.0) * 1.75
}

/// 由中心线点列（x, y, 半径）构建可变宽度轮廓（rnote 同款）：
/// 每点沿法线 ±偏移半径，返回闭合轮廓点列（左边界正向 + 右边界反向）。
/// 法线用中点差分（前后点方向），保证相邻带在共享点处偏移一致，无缝衔接。
fn build_outline(pts: &[(f32, f32, f32)]) -> Vec<(f32, f32)> {
    let n = pts.len();
    if n < 2 {
        return vec![];
    }
    let mut left = Vec::with_capacity(n);
    let mut right = Vec::with_capacity(n);
    for i in 0..n {
        let (x, y, r) = pts[i];
        let (dx, dy) = if i == 0 {
            (pts[1].0 - x, pts[1].1 - y)
        } else if i == n - 1 {
            (x - pts[i - 1].0, y - pts[i - 1].1)
        } else {
            (pts[i + 1].0 - pts[i - 1].0, pts[i + 1].1 - pts[i - 1].1)
        };
        let l = (dx * dx + dy * dy).sqrt();
        let (nx, ny) = if l > 1e-6 {
            (-dy / l, dx / l)
        } else {
            (1.0, 0.0)
        };
        left.push((x + nx * r, y + ny * r));
        right.push((x - nx * r, y - ny * r));
    }
    let mut outline = left;
    outline.extend(right.iter().rev());
    outline
}

/// 合并脏矩形
fn merge_rect(dirty: &mut Option<RECT>, r: &RECT) {
    match dirty {
        None => *dirty = Some(*r),
        Some(d) => {
            d.left = d.left.min(r.left);
            d.top = d.top.min(r.top);
            d.right = d.right.max(r.right);
            d.bottom = d.bottom.max(r.bottom);
        }
    }
}

/// 模型器输出点转 pen_path 点列（带半径）
fn modeler_pts_to_path(results: &[ink_stroke_modeler_rs::ModelerResult]) -> Vec<(f32, f32, f32)> {
    results
        .iter()
        .map(|r| (r.pos.0 as f32, r.pos.1 as f32, width_r(r.pressure as f32)))
        .collect()
}

/// 整笔轮廓重填 + 端点圆帽，返回脏矩形
fn redraw_pen(state: &mut OverlayState, new_pts: &[(f32, f32, f32)]) -> Option<RECT> {
    let mut dirty: Option<RECT> = None;

    if state.pen_path.is_empty() && !new_pts.is_empty() {
        let (cx, cy, r) = new_pts[0];
        let rect = state.canvas.fill_dot(cx, cy, r);
        merge_rect(&mut dirty, &rect);
    }
    let new_start = state.pen_path.len();
    state.pen_path.extend_from_slice(new_pts);
    let new_end = state.pen_path.len();

    // 整笔轮廓填充（单轮廓，非零环绕）
    let outline = build_outline(&state.pen_path);
    if outline.len() >= 3 {
        let rect = state.canvas.fill_outline(&outline);
        merge_rect(&mut dirty, &rect);
    }
    // 终点圆帽
    if let Some(&(cx, cy, r)) = state.pen_path.last() {
        let rect = state.canvas.fill_dot(cx, cy, r);
        merge_rect(&mut dirty, &rect);
    }

    // dirty 只保留新增段区域（旧区域内容未变）
    let mut new_dirty: Option<RECT> = None;
    for &(px, py, r) in &state.pen_path[new_start.saturating_sub(1)..new_end] {
        let rr = r.ceil() as i32 + 1;
        let rect = RECT {
            left: (px as i32 - rr).max(0),
            top: (py as i32 - rr).max(0),
            right: (px as i32 + rr + 1).min(state.canvas.w),
            bottom: (py as i32 + rr + 1).min(state.canvas.h),
        };
        merge_rect(&mut new_dirty, &rect);
    }
    let _ = dirty;
    new_dirty
}

/// 处理一个采样点：喂给 ink-stroke-modeler，输出平滑点列后轮廓填充
fn handle_point(state: &mut OverlayState, x: f32, y: f32, p: f32, down: bool) -> Option<RECT> {
    // 模型器要求首事件 Down，后续 Move，抬起 Up
    let event_type = if !down {
        ModelerInputEventType::Up
    } else if state.in_stroke {
        ModelerInputEventType::Move
    } else {
        ModelerInputEventType::Down
    };
    let input = ModelerInput {
        event_type,
        pos: (x as f64, y as f64),
        time: state.start_time.elapsed().as_secs_f64(),
        pressure: p as f64,
    };
    let results = match state.stroke_modeler.update(input) {
        Ok(r) => r,
        Err(_) => return None, // Duplicate/负时间等，忽略
    };
    let pts = modeler_pts_to_path(&results);

    if !down {
        // 抬起：补最后一段轮廓 + 终点圆帽，清空并重置模型器
        state.in_stroke = false;
        let mut dirty = redraw_pen(state, &pts);
        if let Some(&(cx, cy, r)) = state.pen_path.last() {
            let rect = state.canvas.fill_dot(cx, cy, r);
            merge_rect(&mut dirty, &rect);
        }
        state.pen_path.clear();
        let params = modeler_params();
        let _ = state.stroke_modeler.reset_w_params(params);
        state.start_time = Instant::now();
        return dirty;
    }

    state.in_stroke = true;
    redraw_pen(state, &pts)
}

fn modeler_params() -> ModelerParams {
    ModelerParams {
        sampling_min_output_rate: 120.0,
        sampling_end_of_stroke_stopping_distance: 0.01,
        sampling_end_of_stroke_max_iterations: 20,
        sampling_max_outputs_per_call: 200,
        stylus_state_modeler_max_input_samples: 20,
        ..ModelerParams::suggested()
    }
}

// ── 动态量程（修复核心）：按 hDevice 缓存 caps 读出的逻辑范围 ──

struct DevCtx {
    x_max: f64,
    y_max: f64,
    p_max: f64,
    prev_tip: bool,
}

static CTX: AtomicPtr<HashMap<isize, DevCtx>> = AtomicPtr::new(std::ptr::null_mut());

fn ctx_map() -> &'static mut HashMap<isize, DevCtx> {
    unsafe {
        let p = CTX.load(Ordering::SeqCst);
        if p.is_null() {
            let b = Box::into_raw(Box::new(HashMap::new()));
            let _ = CTX.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
        }
        &mut *CTX.load(Ordering::SeqCst)
    }
}

fn device_name(h: HANDLE) -> Option<String> {
    unsafe {
        let mut len: u32 = 0;
        let _ = GetRawInputDeviceInfoW(Some(h), RIDI_DEVICENAME, None, &mut len);
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let n = GetRawInputDeviceInfoW(
            Some(h),
            RIDI_DEVICENAME,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut len,
        );
        if n == u32::MAX || n == 0 {
            return None;
        }
        buf.truncate(n as usize);
        Some(String::from_utf16_lossy(&buf))
    }
}

/// 获取设备 preparsed data：RIDI_PREPARSEDDATA → 设备路径+CreateFile+HidD → 直接 HidD
fn get_preparsed(h: HANDLE) -> Option<PHIDP_PREPARSED_DATA> {
    unsafe {
        let mut prep = PHIDP_PREPARSED_DATA(0);
        let mut size = std::mem::size_of::<PHIDP_PREPARSED_DATA>() as u32;
        let n = GetRawInputDeviceInfoW(
            Some(h),
            RIDI_PREPARSEDDATA,
            Some(&mut prep as *mut PHIDP_PREPARSED_DATA as *mut core::ffi::c_void),
            &mut size,
        );
        if n != u32::MAX && n != 0 && prep.0 != 0 {
            return Some(prep);
        }

        if let Some(name) = device_name(h) {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let path = PCWSTR(wide.as_ptr());
            let access_modes = [(GENERIC_READ | GENERIC_WRITE).0, (GENERIC_READ).0, 0];
            for access in access_modes {
                if let Ok(handle) = CreateFileW(
                    path,
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                ) {
                    let mut pp = PHIDP_PREPARSED_DATA(0);
                    if HidD_GetPreparsedData(handle, &mut pp) && pp.0 != 0 {
                        return Some(pp);
                    }
                    let _ = CloseHandle(handle);
                }
            }
        }

        let mut pp = PHIDP_PREPARSED_DATA(0);
        if HidD_GetPreparsedData(h, &mut pp) && pp.0 != 0 {
            return Some(pp);
        }
        None
    }
}

/// 从 value caps 提取 GX/GY/压力的逻辑上限
fn load_caps_ranges(ptr: PHIDP_PREPARSED_DATA) -> (f64, f64, f64) {
    unsafe {
        let mut x_max = FALLBACK_MAX_X;
        let mut y_max = FALLBACK_MAX_Y;
        let mut p_max = FALLBACK_MAX_P;

        let mut n: u16 = 0;
        let _ = HidP_GetValueCaps(HidP_Input, std::ptr::null_mut(), &mut n, ptr);
        if n > 0 {
            let mut vc = vec![HIDP_VALUE_CAPS::default(); n as usize];
            let _ = HidP_GetValueCaps(HidP_Input, vc.as_mut_ptr(), &mut n, ptr);
            for c in vc {
                let usage = c.Anonymous.NotRange.Usage;
                if c.UsagePage == 0x01 && usage == 0x30 && c.LogicalMax > 1000 {
                    x_max = c.LogicalMax as f64;
                } else if c.UsagePage == 0x01 && usage == 0x31 && c.LogicalMax > 1000 {
                    y_max = c.LogicalMax as f64;
                } else if c.UsagePage == 0x0D && usage == 0x30 && c.LogicalMax > 255 {
                    p_max = c.LogicalMax as f64;
                }
            }
        }
        (x_max, y_max, p_max)
    }
}

/// 首次见到该设备时构建量程上下文（并打印一行说明）
fn ctx_for(hdev: isize) -> &'static mut DevCtx {
    let map = ctx_map();
    if !map.contains_key(&hdev) {
        let h = HANDLE(hdev as *mut core::ffi::c_void);
        let (x_max, y_max, p_max, from_caps) = match get_preparsed(h) {
            Some(ptr) => {
                let (x, y, p) = load_caps_ranges(ptr);
                (x, y, p, true)
            }
            None => (FALLBACK_MAX_X, FALLBACK_MAX_Y, FALLBACK_MAX_P, false),
        };
        let src = if from_caps { "caps" } else { "⚠ preparsed 不可用，回退常量" };
        println!(
            "[新输入设备 hDev=0x{:X}] 量程({}): X 0..{:.0} Y 0..{:.0} P 0..{:.0}",
            hdev, src, x_max, y_max, p_max
        );
        map.insert(
            hdev,
            DevCtx { x_max, y_max, p_max, prev_tip: false },
        );
    }
    map.get_mut(&hdev).unwrap()
}

/// 从 GetRawInputData 原始 buffer 手工解析 HID 报告
/// 布局: [RAWINPUTHEADER 24B][dwSizeHid 4B][dwCount 4B][报告 dwSizeHid*dwCount 字节]
unsafe fn process_raw_hid(buf: &[u64]) -> Option<RECT> {
    let raw = buf.as_ptr() as *const u8;
    let dw_type = u32::from_le_bytes(std::slice::from_raw_parts(raw, 4).try_into().unwrap());
    if dw_type != 2 {
        return None; // 不是 RIM_TYPEHID
    }
    let dw_size_hid =
        u32::from_le_bytes(std::slice::from_raw_parts(raw.add(24), 4).try_into().unwrap()) as usize;
    let dw_count =
        u32::from_le_bytes(std::slice::from_raw_parts(raw.add(28), 4).try_into().unwrap()) as usize;
    if dw_size_hid == 0 || dw_count == 0 {
        return None;
    }
    let base = raw.add(32);
    let hdev =
        usize::from_le_bytes(std::slice::from_raw_parts(raw.add(8), 8).try_into().unwrap()) as isize;

    let state = &mut *STATE.load(Ordering::SeqCst);
    let ctx = ctx_for(hdev);

    let mut dirty: Option<RECT> = None;
    for i in 0..dw_count {
        let data = std::slice::from_raw_parts(base.add(i * dw_size_hid), dw_size_hid);
        if data.len() < 8 {
            continue;
        }
        let switches = data[1];
        let x = ((data[3] as u32) << 8) | data[2] as u32;
        let y = ((data[5] as u32) << 8) | data[4] as u32;
        let press = ((data[7] as u32) << 8) | data[6] as u32;
        if x as f64 > ctx.x_max * 1.5 || y as f64 > ctx.y_max * 1.5 {
            continue; // 明显超出量程的坏报告
        }
        let sx = (x.min(ctx.x_max as u32) as f64 / ctx.x_max * (state.canvas.w - 1) as f64) as f32;
        let sy = (y.min(ctx.y_max as u32) as f64 / ctx.y_max * (state.canvas.h - 1) as f64) as f32;
        let pnorm = (press as f64 / ctx.p_max).clamp(0.0, 1.0) as f32;
        let down = (switches & 0x05) != 0;

        // 落笔沿打印一行换算结果（对照屏幕上的笔尖位置）
        if down && !ctx.prev_tip {
            println!(
                "[0x{:X}] down x={} y={} p={:.3} -> scr=({:.0},{:.0})",
                hdev, x, y, pnorm, sx, sy
            );
        }
        ctx.prev_tip = down;

        if let Some(rect) = handle_point(state, sx, sy, pnorm, down) {
            merge_rect(&mut dirty, &rect);
        }
    }
    dirty
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if STATE.load(Ordering::SeqCst).is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    match msg {
        WM_INPUT => {
            // 笔报告到达 = 笔在范围内：拦截输入（清除 WS_EX_TRANSPARENT），重置离开计时
            set_input_blocking(hwnd, true);
            let _ = KillTimer(Some(hwnd), TIMER_UNBLOCK);

            let hraw = HRAWINPUT(lparam.0 as *mut core::ffi::c_void);
            let mut size: u32 = 0;
            let _ = GetRawInputData(hraw, RID_INPUT, None, &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32);
            if size > 0 {
                let n = ((size as usize) + 7) / 8;
                let mut buf = vec![0u64; n];
                let written = GetRawInputData(
                    hraw,
                    RID_INPUT,
                    Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                    &mut size,
                    std::mem::size_of::<RAWINPUTHEADER>() as u32,
                );
                if written > 0 {
                    if let Some(dirty) = process_raw_hid(&buf) {
                        let state = &mut *STATE.load(Ordering::SeqCst);
                        state.canvas.present_rect(&dirty);
                    }
                }
            }
            let _ = SetTimer(Some(hwnd), TIMER_UNBLOCK, UNBLOCK_DELAY_MS, None);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 as usize == TIMER_UNBLOCK {
                let _ = KillTimer(Some(hwnd), TIMER_UNBLOCK);
                // 笔离开：设 WS_EX_TRANSPARENT 恢复穿透
                set_input_blocking(hwnd, false);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u16;
            if key == VK_ESCAPE.0 as u16 {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            if key == b'C' as u16 {
                let state = &mut *STATE.load(Ordering::SeqCst);
                state.pen_path.clear();
                state.canvas.clear();
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() -> windows::core::Result<()> {
    unsafe {
        println!("=== 全屏透明涂鸦【动态量程修复版】 ===");
        let class = register_window_class("WmPointerOverlayDbg", Some(wnd_proc));
        let hwnd = create_overlay_window(class);

        let mut canvas = OverlayCanvas::create(hwnd);
        // 笔迹颜色：经典蓝
        canvas.color = (37, 99, 235);
        // 近透明底色常驻 alpha=2：肉眼不可见，但窗口可命中、可收 WM_INPUT
        let mut state = OverlayState {
            canvas,
            pen_path: Vec::new(),
            stroke_modeler: StrokeModeler::default(),
            start_time: Instant::now(),
            in_stroke: false,
        };
        let _ = state.stroke_modeler.reset_w_params(modeler_params());
        state.canvas.set_bg_alpha(BG_BLOCK);
        // 初始穿透（WS_EX_TRANSPARENT），鼠标可正常操作；笔事件到达时自动唤醒拦截
        set_input_blocking(hwnd, false);
        STATE.store(Box::into_raw(Box::new(state)), Ordering::SeqCst);

        // 注册 Digitizer 设备收笔报告（WM_INPUT 不依赖 hit test，穿透时也能收到）
        let mut devices = [
            RAWINPUTDEVICE {
                usUsagePage: 0x0D,
                usUsage: 0x01,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
            RAWINPUTDEVICE {
                usUsagePage: 0x0D,
                usUsage: 0x02,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
        ];
        let r = RegisterRawInputDevices(&mut devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        println!("RegisterRawInputDevices: {:?}", r);

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(hwnd);

        println!("全屏透明涂鸦已启动（WM_INPUT + 动态量程 + ink-stroke-modeler）。C 清屏、Esc 退出。");
        run_loop();

        let p = STATE.swap(std::ptr::null_mut(), Ordering::SeqCst);
        drop(Box::from_raw(p));
        Ok(())
    }
}
