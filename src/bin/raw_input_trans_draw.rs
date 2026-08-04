// 全屏透明涂鸦 overlay（单层窗口，WM_INPUT 输入，rnote "建模"美化）：
//  - 单层 WS_EX_LAYERED 窗口 + UpdateLayeredWindow(32bit BGRA alpha) 合成
//  - 输入：WM_INPUT（Raw Input）手工解析 HID 报告，任何窗口状态都能收到
//  - 线条：ink-stroke-modeler（rnote 第三种美化"建模"同款）——
//    原始采样点(位置+时间+压力)输入模型器，输出 120Hz 均匀重采样 + 位置/压力双平滑的点列，
//    再转可变宽度轮廓（法线偏移 + cairo 抗锯齿填充 + 端点圆帽）
//  - 压力宽度为线性映射（用户 rnote 设置为线性）
//  - 拦截：笔事件到达清 WS_EX_TRANSPARENT 拦截，笔离开 500ms 后恢复穿透
//  - C 清屏，Esc 退出

#![allow(unsafe_op_in_unsafe_fn)]

#[path = "../common.rs"]
mod common;

use common::*;
use ink_stroke_modeler_rs::{ModelerInput, ModelerInputEventType, ModelerParams, StrokeModeler};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_INPUT: u32 = 0x00FF;
const TIMER_UNBLOCK: usize = 1;
const UNBLOCK_DELAY_MS: u32 = 500;
// 近透明底色 alpha=2（0.01*255）：肉眼不可见，但窗口可命中/可收指针消息
const BG_BLOCK: u8 = 2;

// XP-Pen 板面逻辑范围（Generic X/Y logical max）
const MAX_RAW_X: i64 = 25400;
const MAX_RAW_Y: i64 = 15875;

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

    let state = &mut *STATE.load(Ordering::SeqCst);

    let mut dirty: Option<RECT> = None;
    for i in 0..dw_count {
        let data = std::slice::from_raw_parts(base.add(i * dw_size_hid), dw_size_hid);
        if data.len() < 8 {
            continue;
        }
        let switches = data[1];
        let x = (data[2] as u32) | ((data[3] as u32) << 8);
        let y = (data[4] as u32) | ((data[5] as u32) << 8);
        let press = (data[6] as u32) | ((data[7] as u32) << 8);
        if x > 0x1_0000 || y > 0x1_0000 {
            continue;
        }
        let sx = (x.min(MAX_RAW_X as u32) as i64 * (state.canvas.w - 1) as i64 / MAX_RAW_X) as f32;
        let sy = (y.min(MAX_RAW_Y as u32) as i64 * (state.canvas.h - 1) as i64 / MAX_RAW_Y) as f32;
        let pnorm = (press as f32 / 16383.0).clamp(0.0, 1.0);
        let down = (switches & 0x05) != 0;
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
        let class = register_window_class("WmPointerOverlay", Some(wnd_proc));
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

        println!("全屏透明涂鸦已启动（WM_INPUT + ink-stroke-modeler 建模 + cairo）。C 清屏、Esc 退出。");
        run_loop();

        let p = STATE.swap(std::ptr::null_mut(), Ordering::SeqCst);
        drop(Box::from_raw(p));
        Ok(())
    }
}
