// WM_POINTER 数位板测试：
//  - EnableMouseInPointer 让鼠标/数位板(INK 关闭时)也产生 WM_POINTER 消息
//  - 处理 WM_POINTERDOWN / WM_POINTERUPDATE / WM_POINTERUP
//  - GetPointerPenInfo 取压力（0..1024），GetPointerInfo 兜底（mouse/touch 压力固定 0.5）

#![allow(unsafe_op_in_unsafe_fn)]

#[path = "../common.rs"]
mod common;

use common::*;
use std::sync::atomic::{AtomicPtr, Ordering};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{ScreenToClient, UpdateWindow};
use windows::Win32::UI::Input::Pointer::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static APP: AtomicPtr<App> = AtomicPtr::new(std::ptr::null_mut());

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let app_ptr = APP.load(Ordering::SeqCst);
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *app_ptr;

    match msg {
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
            let pointer_id = (wparam.0 & 0xFFFF) as u32;
            let is_down = msg == WM_POINTERDOWN;
            let is_up = msg == WM_POINTERUP;

            let mut pen_info = std::mem::zeroed::<POINTER_PEN_INFO>();
            let mut info = std::mem::zeroed::<POINTER_INFO>();

            if GetPointerPenInfo(pointer_id, &mut pen_info).is_ok() {
                let pf = pen_info.pointerInfo;
                let in_contact = (pf.pointerFlags.0 as u32) & POINTER_FLAG_INCONTACT.0 as u32 != 0;
                if is_down || in_contact {
                    let mut pt = pf.ptPixelLocation;
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let pressure = (pen_info.pressure as f32) / 1024.0;
                    app.update_title(pressure);
                    app.pen(pt.x, pt.y, pressure, !is_up);
                }
            } else if GetPointerInfo(pointer_id, &mut info).is_ok() {
                let in_contact = (info.pointerFlags.0 as u32) & POINTER_FLAG_INCONTACT.0 as u32 != 0;
                if is_down || in_contact {
                    let mut pt = info.ptPixelLocation;
                    let _ = ScreenToClient(hwnd, &mut pt);
                    app.update_title(0.5);
                    app.pen(pt.x, pt.y, 0.5, !is_up);
                }
            }
            LRESULT(0)
        }
        _ => default_wndproc(Some(app), hwnd, msg, wparam, lparam)
            .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam)),
    }
}

fn main() -> windows::core::Result<()> {
    unsafe {
        // 让鼠标（以及 INK 关闭时的数位板）也派发 WM_POINTER 消息
        let _ = EnableMouseInPointer(true);

        let class = register_window_class("WmPointerTest", Some(wnd_proc));
        let hwnd = create_window(class, "WM_POINTER 数位板测试 - 用笔涂鸦 | C 清屏 | Esc 退出");

        let app = Box::new(App::new(hwnd));
        APP.store(Box::into_raw(app), Ordering::SeqCst);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        println!("WM_POINTER 测试窗口已打开。用数位笔涂鸦，鼠标也可画。C 清屏，Esc 退出。");
        run_loop();

        let app_ptr = APP.swap(std::ptr::null_mut(), Ordering::SeqCst);
        drop(Box::from_raw(app_ptr));
        Ok(())
    }
}
