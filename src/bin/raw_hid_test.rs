// RAW HID INPUT 数位板测试：
//  - RegisterRawInputDevices 注册 Digitizer (UsagePage 0x0D) + Mouse (0x01/0x02) 设备
//  - 处理 WM_INPUT 消息，GetRawInputData 取出 RAWHID 报告
//  - 字节级解析 [reportId][switches][x:2][y:2][pressure:2]（与 glaspen2 一致），HidP 解析作参考
//  按键：C 清屏，Esc 退出，1/2/3/4 切换坐标逻辑范围（0x1FFF/0x3FFF/0x7FFF/0xFFFF），默认 0x7FFF

#![allow(unsafe_op_in_unsafe_fn)]

#[path = "../common.rs"]
mod common;

use common::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use windows::core::*;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::UpdateWindow;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_INPUT: u32 = 0x00FF;

static APP: AtomicPtr<App> = AtomicPtr::new(std::ptr::null_mut());
static MAX_RAW_X: AtomicU32 = AtomicU32::new(25400); // Generic X logical max
static MAX_RAW_Y: AtomicU32 = AtomicU32::new(15875); // Generic Y logical max

struct Prepared {
    ptr: PHIDP_PREPARSED_DATA,
}

/// 枚举设备的 Input value caps，打印所有字段的 usage/范围，并记录 Generic X/Y 逻辑范围
fn dump_value_caps(p: &Prepared) {
    unsafe {
        let mut len: u16 = 0;
        let _ = HidP_GetValueCaps(HidP_Input, std::ptr::null_mut(), &mut len, p.ptr);
        if len == 0 {
            return;
        }
        let mut caps = vec![HIDP_VALUE_CAPS::default(); len as usize];
        let _ = HidP_GetValueCaps(HidP_Input, caps.as_mut_ptr(), &mut len, p.ptr);
        println!("Input value caps ({len}):");
        static SET_ONCE: AtomicU32 = AtomicU32::new(0);
        let already = SET_ONCE.swap(1, Ordering::Relaxed);
        for c in caps {
            let usage = c.Anonymous.NotRange.Usage;
            if usage != 0 {
                println!(
                    "  UsagePage=0x{:04X} Usage=0x{:04X} ReportID={} BitSize={} Count={} Logical=[{}, {}]",
                    c.UsagePage, usage, c.ReportID, c.BitSize, c.ReportCount, c.LogicalMin, c.LogicalMax
                );
                // 只取第一个设备（MI_01）的 Generic X/Y 范围，避免被 0x00FF 虚拟设备覆盖
                if already == 0 && c.UsagePage == 0x01 && usage == 0x30 && c.LogicalMax > 1000 {
                    MAX_RAW_X.store(c.LogicalMax as u32, Ordering::Relaxed);
                }
                if already == 0 && c.UsagePage == 0x01 && usage == 0x31 && c.LogicalMax > 1000 {
                    MAX_RAW_Y.store(c.LogicalMax as u32, Ordering::Relaxed);
                }
            }
        }
        println!(
            "坐标逻辑范围: X 0-{}  Y 0-{}",
            MAX_RAW_X.load(Ordering::Relaxed),
            MAX_RAW_Y.load(Ordering::Relaxed)
        );
    }
}

/// 为给定 HID 设备句柄获取缓存好的 preparsed data（第一次调用时构建）
fn prepared_for(hdev: isize) -> Option<&'static Prepared> {
    unsafe {
        static CACHE: AtomicPtr<HashMap<isize, Prepared>> = AtomicPtr::new(std::ptr::null_mut());
        let p = CACHE.load(Ordering::SeqCst);
        if p.is_null() {
            let b = Box::into_raw(Box::new(HashMap::new()));
            let _ = CACHE.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
        }
        let cache = &mut *CACHE.load(Ordering::SeqCst);

        if !cache.contains_key(&hdev) {
            let h = HANDLE(hdev as *mut _);
            let ptr = get_preparsed(h);
            if let Some(ptr) = ptr {
                let mut caps = std::mem::zeroed::<HIDP_CAPS>();
                let _ = HidP_GetCaps(ptr, &mut caps);
                println!(
                    "HID 设备 hDev=0x{:X} UsagePage=0x{:04X} Usage=0x{:04X} InputReportLen={}",
                    hdev, caps.UsagePage, caps.Usage, caps.InputReportByteLength
                );
                if caps.UsagePage == 0x0D || caps.UsagePage == 0x01 {
                    dump_value_caps(&Prepared { ptr });
                    cache.insert(hdev, Prepared { ptr });
                }
            } else {
                static LOGGED: AtomicPtr<HashSet<isize>> = AtomicPtr::new(std::ptr::null_mut());
                let lp = LOGGED.load(Ordering::SeqCst);
                if lp.is_null() {
                    let b = Box::into_raw(Box::new(HashSet::new()));
                    let _ = LOGGED.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
                }
                let logged = &mut *LOGGED.load(Ordering::SeqCst);
                if logged.insert(hdev) {
                    println!("hDev=0x{:X} 无法获取 preparsed data，退化为字节解析", hdev);
                }
            }
        }
        cache.get(&hdev).map(|p| &*(p as *const Prepared))
    }
}

/// 获取设备的 preparsed data：依次尝试 RIDI_PREPARSEDDATA、设备名+CreateFile+HidD、直接 HidD
fn get_preparsed(h: HANDLE) -> Option<PHIDP_PREPARSED_DATA> {
    unsafe {
        // 1. RIDI_PREPARSEDDATA
        let mut prep = PHIDP_PREPARSED_DATA(0);
        let mut size = std::mem::size_of::<PHIDP_PREPARSED_DATA>() as u32;
        let n = GetRawInputDeviceInfoW(
            Some(h),
            RIDI_PREPARSEDDATA,
            Some(&mut prep as *mut PHIDP_PREPARSED_DATA as *mut core::ffi::c_void),
            &mut size,
        );
        if n != 0 && prep.0 != 0 {
            return Some(prep);
        }

        // 2. 设备路径 + CreateFileW 打开后再 HidD_GetPreparsedData
        let mut len: u32 = 0;
        let _ = GetRawInputDeviceInfoW(Some(h), RIDI_DEVICENAME, None, &mut len);
        if len > 0 {
            let mut buf = vec![0u16; len as usize];
            let n = GetRawInputDeviceInfoW(
                Some(h),
                RIDI_DEVICENAME,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut len,
            );
            if n > 0 {
                buf.truncate(n as usize);
                let name = String::from_utf16_lossy(&buf);
                static LOGGED_NAMES: AtomicPtr<HashSet<String>> = AtomicPtr::new(std::ptr::null_mut());
                let lp = LOGGED_NAMES.load(Ordering::SeqCst);
                if lp.is_null() {
                    let b = Box::into_raw(Box::new(HashSet::new()));
                    let _ = LOGGED_NAMES.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
                }
                let logged = &mut *LOGGED_NAMES.load(Ordering::SeqCst);
                if logged.insert(name.clone()) {
                    println!("RAW-HID 设备: {}", name);
                }
                let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                let path = PCWSTR(wide.as_ptr());
                // 多访问模式尝试（数位板驱动可能独占设备）
                let access_modes = [
                    (GENERIC_READ | GENERIC_WRITE).0,
                    (GENERIC_READ).0,
                    0x0000_0001, // FILE_READ_DATA
                    0,           // 仅查询
                ];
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
                        if HidD_GetPreparsedData(handle, &mut prep) && prep.0 != 0 {
                            return Some(prep);
                        }
                        let _ = CloseHandle(handle);
                    }
                }
            }
        }

        // 3. 直接对 RAW INPUT 句柄调用 HidD_GetPreparsedData
        let mut prep = PHIDP_PREPARSED_DATA(0);
        if HidD_GetPreparsedData(h, &mut prep) && prep.0 != 0 {
            return Some(prep);
        }
        None
    }
}

/// 从 GetRawInputData 的原始字节 buffer 手工解析 HID 报告
/// 布局: [RAWINPUTHEADER 24B][dwSizeHid 4B][dwCount 4B][报告 dwSizeHid*dwCount 字节]
fn process_raw_hid(hwnd: HWND, app: &mut App, buf: &[u64], total: usize) {
    unsafe {
        let raw = buf.as_ptr() as *const u8;
        let dw_type = u32::from_le_bytes(std::slice::from_raw_parts(raw, 4).try_into().unwrap());
        if dw_type != 2 {
            return; // 不是 RIM_TYPEHID
        }
        let dw_size_hid = u32::from_le_bytes(std::slice::from_raw_parts(raw.add(24), 4).try_into().unwrap()) as usize;
        let dw_count = u32::from_le_bytes(std::slice::from_raw_parts(raw.add(28), 4).try_into().unwrap()) as usize;
        if dw_size_hid == 0 || dw_count == 0 {
            return;
        }
        let base = raw.add(32);
        let data = std::slice::from_raw_parts(base, dw_size_hid * dw_count);

        // 调试日志（节流）
        static LOG_COUNT: AtomicU32 = AtomicU32::new(0);
        let n = LOG_COUNT.fetch_add(1, Ordering::Relaxed);
        let tip_now = data.len() >= 2 && (data[1] & 0x05) != 0;
        let show_detail = tip_now || n < 20 || n % 300 == 0;
        if show_detail {
            let show = dw_size_hid.min(16);
            let mut hex = String::with_capacity(show * 3);
            for i in 0..show {
                hex.push_str(&format!("{:02X} ", *base.add(i)));
            }
            let hdev = usize::from_le_bytes(std::slice::from_raw_parts(raw.add(8), 8).try_into().unwrap());
            println!(
                "RAW-HID hDev=0x{:X} dwSizeHid={} dwCount={} total={} [{}]",
                hdev, dw_size_hid, dw_count, total, hex
            );
        }

        // HidP 解析全部字段（参考）
        let hdev = usize::from_le_bytes(std::slice::from_raw_parts(raw.add(8), 8).try_into().unwrap()) as isize;
        if let Some(p) = prepared_for(hdev) {
            let report = &data[..dw_size_hid];
            let mut gx: u32 = 0;
            let mut gy: u32 = 0;
            let mut dx: u32 = 0;
            let mut press: u32 = 0;
            let mut tip: u32 = 0;
            let r_gx = HidP_GetUsageValue(HidP_Input, 0x01, Some(0), 0x30, &mut gx, p.ptr, report);
            let r_gy = HidP_GetUsageValue(HidP_Input, 0x01, Some(0), 0x31, &mut gy, p.ptr, report);
            let r_dx = HidP_GetUsageValue(HidP_Input, 0x0D, Some(0), 0x30, &mut dx, p.ptr, report);
            let r_press = HidP_GetUsageValue(HidP_Input, 0x0D, Some(0), 0x32, &mut press, p.ptr, report);
            let r_tip = HidP_GetUsageValue(HidP_Input, 0x0D, Some(0), 0x53, &mut tip, p.ptr, report);
            if show_detail {
                println!(
                    "HidP: GX={} GY={} DX={} press={} tip={} (gx={} gy={} dx={} press={} tip={})",
                    gx, gy, dx, press, tip, r_gx.is_ok(), r_gy.is_ok(), r_dx.is_ok(), r_press.is_ok(), r_tip.is_ok()
                );
            }
        }

        for i in 0..dw_count {
            parse_report_bytes(hwnd, app, &data[i * dw_size_hid..], show_detail);
        }
    }
}

/// 字节级解析（与 glaspen2 OverlayForm.ProcessHidInput 一致）：
/// [reportId:1][switches:1][x:2 LE][y:2 LE][pressure:2 LE]
/// tip = switches & 0x05（glaspen2 的用法，兼容 bit0/bit2）
fn parse_report_bytes(hwnd: HWND, app: &mut App, data: &[u8], detail: bool) {
    if data.len() < 8 {
        return;
    }
    let switches = data[1];
    let x = (data[2] as u32) | ((data[3] as u32) << 8);
    let y = (data[4] as u32) | ((data[5] as u32) << 8);
    let press = (data[6] as u32) | ((data[7] as u32) << 8);
    if x > 0x1_0000 || y > 0x1_0000 {
        return;
    }
    if detail {
        println!(
            "bytes: sw=0x{:02X} x={} y={} press={} tip={}",
            switches,
            x,
            y,
            press,
            (switches & 0x05) != 0
        );
    }
    let tip = (switches & 0x05) != 0;
    let max_x = MAX_RAW_X.load(Ordering::Relaxed).max(1);
    let max_y = MAX_RAW_Y.load(Ordering::Relaxed).max(1);
    let (w, h) = client_size(hwnd);
    let sx = (x.min(max_x) as i64 * (w - 1) as i64 / max_x as i64) as i32;
    let sy = (y.min(max_y) as i64 * (h - 1) as i64 / max_y as i64) as i32;
    // 压力逻辑范围常见 0..16383 (0x3FFF)
    let pnorm = (press as f32 / 16383.0).clamp(0.0, 1.0);
    if detail {
        let mut hex = String::new();
        for b in data.iter().take(12) {
            hex.push_str(&format!("{:02X} ", b));
        }
        println!(
            "DRAW: raw=({},{}) -> screen=({},{}) press={} tip={} last={:?} hex=[{}]",
            x, y, sx, sy, pnorm, tip, app.last, hex
        );
    }
    if tip {
        app.update_title(pnorm);
        app.pen(sx, sy, pnorm, true);
    } else {
        app.pen(sx, sy, pnorm, false);
    }
}

/// 直接读设备的输入报告（重叠 IO + 500ms 超时，打印 hex 对比各接口数据）
fn try_direct_read(device_name: &str, report_len: u16) {
    unsafe {
        let wide: Vec<u16> = device_name.encode_utf16().chain(std::iter::once(0)).collect();
        let path = PCWSTR(wide.as_ptr());
        let handle = match CreateFileW(
            path,
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        println!("  [direct-read] 打开成功，等设备报告...");
        let mut buf = vec![0u8; report_len as usize + 1];
        for i in 0..6 {
            let mut ov = OVERLAPPED::default();
            let mut read: u32 = 0;
            let mut slice = buf.as_mut_slice();
            let r = ReadFile(handle, Some(&mut slice), Some(&mut read), Some(&mut ov));
            if r.is_err() {
                // IO_PENDING：等句柄/500ms 超时
                let st = WaitForSingleObject(handle, 500);
                if st != WAIT_OBJECT_0 {
                    break;
                }
                if !GetOverlappedResult(handle, &ov, &mut read, false).is_ok() {
                    break;
                }
            }
            if read > 0 {
                let hex: Vec<String> = buf[..read as usize].iter().map(|b| format!("{:02X}", b)).collect();
                println!("    report[{}]: {}", i, hex.join(" "));
            }
        }
        let _ = CloseHandle(handle);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let app_ptr = APP.load(Ordering::SeqCst);
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *app_ptr;

    match msg {
        WM_INPUT => {
            let hraw = HRAWINPUT(lparam.0 as *mut core::ffi::c_void);
            let mut size: u32 = 0;
            let _ = GetRawInputData(hraw, RID_INPUT, None, &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32);
            if size == 0 {
                return LRESULT(0);
            }
            // u64 对齐分配，保证 RAWINPUT 结构体对齐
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
                process_raw_hid(hwnd, app, &buf, written as usize);
            }
            LRESULT(0)
        }
        // 注意：不处理 WM_LBUTTONDOWN/MOUSEMOVE！
        // 数位板笔按下时 Windows 会同时发 legacy 鼠标消息（坐标=全屏映射），
        // 与 HID 报告（板面映射）叠加会造成双轨迹/扇形。
        _ => default_wndproc(Some(app), hwnd, msg, wparam, lparam)
            .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam)),
    }
}

/// 枚举系统里所有 raw input 设备，打印 VID/PID/usage（调试用）
fn enum_raw_input_devices() {
    unsafe {
        let mut count: u32 = 0;
        let _ = GetRawInputDeviceList(None, &mut count, std::mem::size_of::<RAWINPUTDEVICELIST>() as u32);
        if count == 0 {
            println!("无 raw input 设备");
            return;
        }
        let mut list = vec![RAWINPUTDEVICELIST::default(); count as usize];
        let n = GetRawInputDeviceList(
            Some(list.as_mut_ptr()),
            &mut count,
            std::mem::size_of::<RAWINPUTDEVICELIST>() as u32,
        );
        println!("raw input 设备 ({n}):");
        for d in &list[..n as usize] {
            let mut info = RID_DEVICE_INFO::default();
            info.cbSize = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
            let mut size = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
            let ok = GetRawInputDeviceInfoW(
                Some(d.hDevice),
                RIDI_DEVICEINFO,
                Some(&mut info as *mut RID_DEVICE_INFO as *mut core::ffi::c_void),
                &mut size,
            );
            if ok != 0 && d.dwType == RIM_TYPEHID {
                let hid = info.Anonymous.hid;
                println!(
                    "  HID VID=0x{:04X} PID=0x{:04X} UsagePage=0x{:04X} Usage=0x{:04X}",
                    hid.dwVendorId, hid.dwProductId, hid.usUsagePage, hid.usUsage
                );
                if hid.usUsagePage == 0x0D {
                    // digitizer：打印设备路径 + 尝试打开并 dump caps
                    let mut len: u32 = 0;
                    let _ = GetRawInputDeviceInfoW(Some(d.hDevice), RIDI_DEVICENAME, None, &mut len);
                    if len > 0 {
                        let mut buf = vec![0u16; len as usize];
                        let n2 = GetRawInputDeviceInfoW(
                            Some(d.hDevice),
                            RIDI_DEVICENAME,
                            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                            &mut len,
                        );
                        if n2 > 0 {
                            buf.truncate(n2 as usize);
                            let name = String::from_utf16_lossy(&buf);
                            println!("    路径: {}", name);
                            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                            let path = PCWSTR(wide.as_ptr());
                            let access_modes = [
                                (GENERIC_READ | GENERIC_WRITE).0,
                                (GENERIC_READ).0,
                                0x0000_0001, // FILE_READ_DATA
                                0,           // 仅查询
                            ];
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
                                    let mut prep = PHIDP_PREPARSED_DATA(0);
                                    if HidD_GetPreparsedData(handle, &mut prep) && prep.0 != 0 {
                                        let mut caps = std::mem::zeroed::<HIDP_CAPS>();
                                        let _ = HidP_GetCaps(prep, &mut caps);
                                        println!(
                                            "    打开成功! UsagePage=0x{:04X} Usage=0x{:04X} ReportLen={}",
                                            caps.UsagePage, caps.Usage, caps.InputReportByteLength
                                        );
                                        dump_value_caps(&Prepared { ptr: prep });
                                        let _ = HidD_FreePreparsedData(prep);
                                        // 直接读该设备的报告（最多 6 份，每份等 500ms）
                                        try_direct_read(&name, caps.InputReportByteLength);
                                        break;
                                    }
                                    let _ = CloseHandle(handle);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn main() -> windows::core::Result<()> {
    unsafe {
        enum_raw_input_devices();
        let class = register_window_class("RawHidTest", Some(wnd_proc));
        let hwnd = create_window(class, "RAW HID 数位板测试 - 用笔涂鸦 | C 清屏 | Esc 退出");

        let mut devices = [
            RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02, // Generic Desktop Mouse（鼠标模拟集合带 y/压力）
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
            RAWINPUTDEVICE {
                usUsagePage: 0x0D,
                usUsage: 0x01, // Digitizer
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
            RAWINPUTDEVICE {
                usUsagePage: 0x0D,
                usUsage: 0x02, // Pen
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
        ];
        let r = RegisterRawInputDevices(&mut devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        println!("RegisterRawInputDevices: {:?}", r);

        let app = Box::new(App::new(hwnd));
        APP.store(Box::into_raw(app), Ordering::SeqCst);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        println!("RAW HID 测试窗口已打开。用数位笔涂鸦。C 清屏，Esc 退出，1-4 切换坐标范围。");
        run_loop();

        let app_ptr = APP.swap(std::ptr::null_mut(), Ordering::SeqCst);
        drop(Box::from_raw(app_ptr));
        Ok(())
    }
}
