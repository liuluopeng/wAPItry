// RAW HID 坐标偏移诊断（第二份 raw_hid_test，带绘制 + 双源对照）：
// 背景：raw_input_trans_draw 的 WM_INPUT 坐标突然偏移而 WM_POINTER 正常。
// 它把 raw HID 值按【写死量程 25400x15875】线性铺到整个虚拟屏幕；
// WM_POINTER 则由系统按驱动映射换算。环境一变（驱动更新 / 开关 Windows Ink /
// 多屏 / 改分辨率）两者就会分叉。
//
// 本工具：
//  启动打印：raw input 设备清单 / digitizer value caps 真实逻辑范围 /
//            GetPointerDeviceRects 驱动映射 / 显示器布局
//  绘制：默认用【动态量程】（按 hDevice 缓存 caps 的 LogicalMax 归一化）画笔迹
//        —— 即 overlay 的候选修复方案，画出来不偏即验证成功
//  按键：P 切换 WM_INPUT(动态量程)/WM_POINTER 双源对照
//        C 清屏  M 重印映射快照  Esc 退出
//  控制台：笔按下/抬起沿打印报告明细（bytes vs HidP 对照），抬笔打印小结

#![allow(unsafe_op_in_unsafe_fn)]

#[path = "../common.rs"]
mod common;

use common::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use windows::core::*;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Controls::POINTER_DEVICE_INFO;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::Input::Pointer::*;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_INPUT: u32 = 0x00FF;

// overlay (raw_input_trans_draw) 里写死的假设（作为 caps 缺失时的回退）
const ASSUME_MAX_X: u32 = 25400;
const ASSUME_MAX_Y: u32 = 15875;
const ASSUME_MAX_P: u32 = 16383;

const PRINT_EVERY: u64 = 5000; // 每 N 个报告强制打印一条明细
const STATS_EVERY: u64 = 20000;

static APP: AtomicPtr<App> = AtomicPtr::new(std::ptr::null_mut());
static POINTER_MODE: AtomicBool = AtomicBool::new(false); // P 切换绘制源
// 最新 WM_POINTER 屏幕像素位置（数值对照用，任何模式都记录）
static PTR_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(i32::MAX);
static PTR_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(i32::MAX);

// ── 全局缓存 ──

static STATS: AtomicPtr<HashMap<isize, DevStats>> = AtomicPtr::new(std::ptr::null_mut());
static PREPARED: AtomicPtr<HashMap<isize, Box<Prepared>>> = AtomicPtr::new(std::ptr::null_mut());
static SEEN: AtomicPtr<HashSet<isize>> = AtomicPtr::new(std::ptr::null_mut());
static DEVINFO: AtomicPtr<HashMap<isize, String>> = AtomicPtr::new(std::ptr::null_mut());

fn stats_map() -> &'static mut HashMap<isize, DevStats> {
    unsafe {
        let p = STATS.load(Ordering::SeqCst);
        if p.is_null() {
            let b = Box::into_raw(Box::new(HashMap::new()));
            let _ = STATS.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
        }
        &mut *STATS.load(Ordering::SeqCst)
    }
}

fn prepared_map() -> &'static mut HashMap<isize, Box<Prepared>> {
    unsafe {
        let p = PREPARED.load(Ordering::SeqCst);
        if p.is_null() {
            let b = Box::into_raw(Box::new(HashMap::new()));
            let _ = PREPARED.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
        }
        &mut *PREPARED.load(Ordering::SeqCst)
    }
}

fn seen_set() -> &'static mut HashSet<isize> {
    unsafe {
        let p = SEEN.load(Ordering::SeqCst);
        if p.is_null() {
            let b = Box::into_raw(Box::new(HashSet::new()));
            let _ = SEEN.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
        }
        &mut *SEEN.load(Ordering::SeqCst)
    }
}

fn devinfo_map() -> &'static mut HashMap<isize, String> {
    unsafe {
        let p = DEVINFO.load(Ordering::SeqCst);
        if p.is_null() {
            let b = Box::into_raw(Box::new(HashMap::new()));
            let _ = DEVINFO.compare_exchange(std::ptr::null_mut(), b, Ordering::SeqCst, Ordering::SeqCst);
        }
        &mut *DEVINFO.load(Ordering::SeqCst)
    }
}

// ── 数据结构 ──

/// 单设备统计（针对 overlay 的字节级解析路径）
struct DevStats {
    seq: u64,
    n_valid: u64,
    n_short: u64,
    sizes: HashSet<usize>,
    x_min: u32,
    x_max: u32,
    y_min: u32,
    y_max: u32,
    p_min: u32,
    p_max: u32,
    // HidP 参考值：GX/GY = 位置（与字节解析同字段），0D/30 = 压力候选
    gx_min: i64,
    gx_max: i64,
    gy_min: i64,
    gy_max: i64,
    dz_min: i64,
    dz_max: i64,
    has_gxy: bool,
    has_dz: bool,
    mismatch: u64, // 字节解析与 HidP 参考值明显不一致的报告数
    prev_tip: bool,
}

impl DevStats {
    fn new() -> Self {
        DevStats {
            seq: 0,
            n_valid: 0,
            n_short: 0,
            sizes: HashSet::new(),
            x_min: u32::MAX,
            x_max: 0,
            y_min: u32::MAX,
            y_max: 0,
            p_min: u32::MAX,
            p_max: 0,
            gx_min: i64::MAX,
            gx_max: 0,
            gy_min: i64::MAX,
            gy_max: 0,
            dz_min: i64::MAX,
            dz_max: 0,
            has_gxy: false,
            has_dz: false,
            mismatch: 0,
            prev_tip: false,
        }
    }
}

/// HidP value cap（非 range），用于逐字段参考解析
struct CapInfo {
    page: u16,
    usage: u16,
    link: u16,
    log_max: i32,
}

struct Prepared {
    ptr: PHIDP_PREPARSED_DATA,
    caps: Vec<CapInfo>,
}

impl Prepared {
    /// 某 usage 的逻辑上限（caps 里查）
    fn cap_log_max(&self, page: u16, usage: u16) -> Option<i32> {
        self.caps
            .iter()
            .find(|c| c.page == page && c.usage == usage)
            .map(|c| c.log_max)
    }

    /// 读单个 usage 值（按 caps 记录的 link collection）
    fn value(&self, page: u16, usage: u16, report: &[u8]) -> Option<u32> {
        for c in &self.caps {
            if c.page == page && c.usage == usage {
                let mut v = 0u32;
                let r = unsafe {
                    HidP_GetUsageValue(HidP_Input, page, Some(c.link), usage, &mut v, self.ptr, report)
                };
                return if r.0 >= 0 { Some(v) } else { None };
            }
        }
        None
    }

    /// 逐字段参考解析，返回可打印字符串
    fn probe(&self, report: &[u8]) -> String {
        let mut s = String::new();
        for c in &self.caps {
            let mut v = 0u32;
            let r = unsafe {
                HidP_GetUsageValue(HidP_Input, c.page, Some(c.link), c.usage, &mut v, self.ptr, report)
            };
            if r.0 >= 0 {
                s.push_str(&format!("{}={} ", label(c.page, c.usage), v));
            } else {
                s.push_str(&format!("{}=!{:08X} ", label(c.page, c.usage), r.0 as u32));
            }
        }
        s
    }
}

fn label(page: u16, usage: u16) -> String {
    match (page, usage) {
        (0x01, 0x30) => "GX".into(),
        (0x01, 0x31) => "GY".into(),
        (0x0D, 0x30) => "DX".into(),
        (0x0D, 0x31) => "DY".into(),
        (0x0D, 0x32) => "DZ".into(),
        (0x0D, 0x3C) => "ALT".into(),
        (0x0D, 0x3D) => "AZI".into(),
        (0x0D, 0x3E) => "TWI".into(),
        (0x0D, 0x3F) => "WTIP".into(),
        (0x0D, 0x40) => "HTIP".into(),
        (0x0D, 0x42) => "TIPS".into(),
        (0x0D, 0x44) => "BARR".into(),
        (0x0D, 0x45) => "ERAS".into(),
        (0x0D, 0x48) => "INVT".into(),
        (0x0D, 0x49) => "XTLT".into(),
        (0x0D, 0x4A) => "YTLT".into(),
        (0x0D, 0x4B) => "TOUC".into(),
        (0x0D, 0x51) => "CTID".into(),
        (0x0D, 0x53) => "TIP?".into(),
        (page, usage) => format!("u{:02X}_{:02X}", page, usage),
    }
}

// ── preparsed / caps ──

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
        if n != u32::MAX && n != 0 && prep.0 != 0 {
            return Some(prep);
        }

        // 2. 设备路径 + CreateFileW 后 HidD_GetPreparsedData
        if let Some(name) = device_name(h) {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let path = PCWSTR(wide.as_ptr());
            let access_modes = [
                (GENERIC_READ | GENERIC_WRITE).0,
                (GENERIC_READ).0,
                0, // 仅查询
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
                    let mut pp = PHIDP_PREPARSED_DATA(0);
                    if HidD_GetPreparsedData(handle, &mut pp) && pp.0 != 0 {
                        return Some(pp);
                    }
                    let _ = CloseHandle(handle);
                }
            }
        }

        // 3. 直接对 raw input 句柄调用
        let mut pp = PHIDP_PREPARSED_DATA(0);
        if HidD_GetPreparsedData(h, &mut pp) && pp.0 != 0 {
            return Some(pp);
        }
        None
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

/// 加载 caps 并打印所有 Input value 字段（真实逻辑范围一目了然）
fn load_prepared(ptr: PHIDP_PREPARSED_DATA) -> Box<Prepared> {
    unsafe {
        let mut p = Box::new(Prepared { ptr, caps: Vec::new() });

        let mut caps = std::mem::zeroed::<HIDP_CAPS>();
        let _ = HidP_GetCaps(ptr, &mut caps);
        println!(
            "  HidP caps: UsagePage=0x{:04X} Usage=0x{:04X} InputReportLen={}",
            caps.UsagePage, caps.Usage, caps.InputReportByteLength
        );

        let mut n: u16 = 0;
        let _ = HidP_GetValueCaps(HidP_Input, std::ptr::null_mut(), &mut n, ptr);
        if n > 0 {
            let mut vc = vec![HIDP_VALUE_CAPS::default(); n as usize];
            let _ = HidP_GetValueCaps(HidP_Input, vc.as_mut_ptr(), &mut n, ptr);
            println!("  Input value caps ({}):", n);
            for c in vc {
                let usage = c.Anonymous.NotRange.Usage;
                if usage == 0 {
                    continue;
                }
                println!(
                    "    Page=0x{:04X} Usage=0x{:04X} ({}) ReportID={} BitSize={} Link={} Logical=[{}, {}]",
                    c.UsagePage,
                    usage,
                    label(c.UsagePage, usage),
                    c.ReportID,
                    c.BitSize,
                    c.LinkCollection,
                    c.LogicalMin,
                    c.LogicalMax
                );
                p.caps.push(CapInfo {
                    page: c.UsagePage,
                    usage,
                    link: c.LinkCollection,
                    log_max: c.LogicalMax,
                });

                // 与 overlay 假设对照标注
                let lm = c.LogicalMax;
                if c.UsagePage == 0x01 && usage == 0x30 && lm > 1000 {
                    if lm as u32 == ASSUME_MAX_X {
                        println!("      ↑ 与 overlay 假设的 X 量程一致");
                    } else {
                        println!(
                            "      ⚠ X 量程实测上限 {} ≠ overlay 假设 {}（比例 {:.4}）",
                            lm,
                            ASSUME_MAX_X,
                            lm as f64 / ASSUME_MAX_X as f64
                        );
                    }
                }
                if c.UsagePage == 0x01 && usage == 0x31 && lm > 1000 {
                    if lm as u32 == ASSUME_MAX_Y {
                        println!("      ↑ 与 overlay 假设的 Y 量程一致");
                    } else {
                        println!(
                            "      ⚠ Y 量程实测上限 {} ≠ overlay 假设 {}（比例 {:.4}）",
                            lm,
                            ASSUME_MAX_Y,
                            lm as f64 / ASSUME_MAX_Y as f64
                        );
                    }
                }
                if c.UsagePage == 0x0D && (usage == 0x30 || usage == 0x32) && lm > 1000 && lm != ASSUME_MAX_P as i32 {
                    println!("      （注意：digitizer 数值字段上限 {}，压力若走此字段则 ≠ 假设 {}）", lm, ASSUME_MAX_P);
                }
            }
        }
        p
    }
}

/// 每个新出现的 raw input 设备：打印名称 / VID-PID / caps / 系统映射
fn first_seen(hdev: isize) {
    let fresh = seen_set().insert(hdev);
    if !fresh {
        return;
    }
    unsafe {
        let h = HANDLE(hdev as *mut core::ffi::c_void);

        // 设备标识（小结里显示用）
        let mut tag = format!("hDev=0x{:X}", hdev);
        let mut info = RID_DEVICE_INFO::default();
        info.cbSize = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
        let mut size = std::mem::size_of::<RID_DEVICE_INFO>() as u32;
        let ok = GetRawInputDeviceInfoW(
            Some(h),
            RIDI_DEVICEINFO,
            Some(&mut info as *mut RID_DEVICE_INFO as *mut core::ffi::c_void),
            &mut size,
        );
        if ok != u32::MAX && info.dwType == RIM_TYPEHID {
            let hid = info.Anonymous.hid;
            tag = format!(
                "hDev=0x{:X} [VID_{:04X} PID_{:04X} page=0x{:04X} usage=0x{:04X}]",
                hdev, hid.dwVendorId, hid.dwProductId, hid.usUsagePage, hid.usUsage
            );
            println!(
                "新 RAW INPUT 设备 {}",
                tag
            );
            println!(
                "  VID=0x{:04X} PID=0x{:04X} UsagePage=0x{:04X} Usage=0x{:04X}",
                hid.dwVendorId, hid.dwProductId, hid.usUsagePage, hid.usUsage
            );
        } else {
            println!("新 RAW INPUT 设备 {}", tag);
        }
        devinfo_map().insert(hdev, tag);

        if let Some(name) = device_name(h) {
            println!("  路径: {}", name);
        }

        // 系统给这块板子分配的映射（WM_POINTER 用的就是它）
        let mut act = RECT::default();
        let mut disp = RECT::default();
        match GetPointerDeviceRects(h, &mut act, &mut disp) {
            Ok(_) => println!(
                "  GetPointerDeviceRects: 板子活动区({},{})-({},{}) → 屏幕({},{})-({},{})",
                act.left, act.top, act.right, act.bottom, disp.left, disp.top, disp.right, disp.bottom
            ),
            Err(e) => println!("  GetPointerDeviceRects 失败: {:08X}", e.code().0 as u32),
        }

        if let Some(ptr) = get_preparsed(h) {
            let p = load_prepared(ptr);
            prepared_map().insert(hdev, p);
        } else {
            println!("  无法获取 preparsed data，只有字节解析可用");
        }
        println!();
    }
}

// ── 映射快照 ──

unsafe extern "system" fn mon_proc(hmon: HMONITOR, _hdc: HDC, rect: *mut RECT, _data: LPARAM) -> BOOL {
    static IDX: AtomicU32 = AtomicU32::new(0);
    let i = IDX.fetch_add(1, Ordering::Relaxed);
    let r = &*rect;
    println!(
        "  显示器#{} hmon={:#x} ({},{})-({},{})  {}x{}",
        i,
        hmon.0 as usize,
        r.left,
        r.top,
        r.right,
        r.bottom,
        r.right - r.left,
        r.bottom - r.top
    );
    BOOL(1)
}

/// 打印当前显示器布局 + 系统指针设备映射（WM_POINTER 的事实来源）
fn print_mapping_snapshot() {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let cx = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let cy = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        println!("虚拟屏幕: ({},{}) {}x{}", x, y, cx, cy);
        println!("显示器:");
        let _ = EnumDisplayMonitors(None, None, Some(mon_proc), LPARAM(0));

        println!("指针设备 (GetPointerDevices):");
        let mut n: u32 = 0;
        if GetPointerDevices(&mut n, None).is_err() || n == 0 {
            println!("  无 / 调用失败");
            return;
        }
        let mut v = vec![POINTER_DEVICE_INFO::default(); n as usize];
        if GetPointerDevices(&mut n, Some(v.as_mut_ptr())).is_err() {
            println!("  枚举失败");
            return;
        }
        for d in &v[..n as usize] {
            println!(
                "  type={} handle={:#x} monitor={:#x}",
                d.pointerDeviceType.0, d.device.0 as usize, d.monitor.0 as usize
            );
            let mut act = RECT::default();
            let mut disp = RECT::default();
            match GetPointerDeviceRects(d.device, &mut act, &mut disp) {
                Ok(_) => println!(
                    "    板子活动区({},{})-({},{}) → 屏幕({},{})-({},{})",
                    act.left, act.top, act.right, act.bottom, disp.left, disp.top, disp.right, disp.bottom
                ),
                Err(e) => println!("    GetPointerDeviceRects 失败: {:08X}", e.code().0 as u32),
            }
        }
        println!();
    }
}

// ── 报告处理 ──

/// overlay 同款字节解析：[reportId:1][switches:1][x:2 LE][y:2 LE][pressure:2 LE]
fn byte_fields(data: &[u8]) -> Option<(u8, u32, u32, u32)> {
    if data.len() < 8 {
        return None;
    }
    let sw = data[1];
    let x = ((data[3] as u32) << 8) | data[2] as u32;
    let y = ((data[5] as u32) << 8) | data[4] as u32;
    let p = ((data[7] as u32) << 8) | data[6] as u32;
    Some((sw, x, y, p))
}

fn fmt_range(mn: i64, mx: i64, has: bool) -> String {
    if has {
        format!("[{}..{}]", mn, mx)
    } else {
        "[无数据]".into()
    }
}

fn print_stats(hdev: isize, st: &DevStats) {
    let tag = devinfo_map()
        .get(&hdev)
        .cloned()
        .unwrap_or_else(|| format!("hDev=0x{:X}", hdev));
    let mut sizes: Vec<usize> = st.sizes.iter().copied().collect();
    sizes.sort();
    println!(
        "── {} 小结: 序号#{} 有效={} 过短跳过={} 报告长度{:?}",
        tag, st.seq, st.n_valid, st.n_short, sizes
    );
    if st.n_valid == 0 {
        println!();
        return;
    }
    println!(
        "   字节解析实测: X[{}..{}] Y[{}..{}] P[{}..{}]（本次划动覆盖，非全量程）",
        st.x_min, st.x_max, st.y_min, st.y_max, st.p_min, st.p_max
    );

    // 该设备 caps 的真实量程，与 overlay 写死假设对照
    let prep = prepared_map().get(&hdev).map(|p| &**p);
    if let Some(pr) = prep {
        let cx = pr.cap_log_max(0x01, 0x30);
        let cy = pr.cap_log_max(0x01, 0x31);
        let cp = pr.cap_log_max(0x0D, 0x30);
        println!(
            "   设备 caps 量程: GX 0..{} GY 0..{} 压力(0D/30) 0..{}",
            cx.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            cy.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
            cp.map(|v| v.to_string()).unwrap_or_else(|| "-".into()),
        );
        match cx {
            Some(m) if m as u32 == ASSUME_MAX_X => {}
            Some(m) => println!(
                "   ⚠ 该设备 GX 上限 {} ≠ overlay 写死 {} → 笔迹 X 被放大 {:.3} 倍",
                m,
                ASSUME_MAX_X,
                m as f64 / ASSUME_MAX_X as f64
            ),
            None => {}
        }
        match cy {
            Some(m) if m as u32 == ASSUME_MAX_Y => {}
            Some(m) => println!(
                "   ⚠ 该设备 GY 上限 {} ≠ overlay 写死 {} → 笔迹 Y 被放大 {:.3} 倍",
                m,
                ASSUME_MAX_Y,
                m as f64 / ASSUME_MAX_Y as f64
            ),
            None => {}
        }
        if let (Some(mx), Some(my)) = (cx, cy) {
            println!(
                "   本次划动覆盖率: X {:.1}%  Y {:.1}%",
                st.x_max as f64 / mx as f64 * 100.0,
                st.y_max as f64 / my as f64 * 100.0
            );
        }
    }

    if st.has_gxy || st.has_dz {
        println!(
            "   HidP 参考: GX{} GY{} 压力(0D/30){}",
            fmt_range(st.gx_min, st.gx_max, st.has_gxy),
            fmt_range(st.gy_min, st.gy_max, st.has_gxy),
            fmt_range(st.dz_min, st.dz_max, st.has_dz)
        );
    }
    if st.mismatch > 0 {
        println!(
            "   ⚠ 字节解析与 HidP 不一致: {}/{} 条（报告布局错位嫌疑）",
            st.mismatch, st.n_valid
        );
    } else if st.has_gxy {
        println!("   ✓ 字节解析与 HidP 一致（布局未变），偏移来自量程/来源变化");
    }
    println!();
}

fn process_raw_hid(hwnd: HWND, app: &mut App, buf: &[u64], total: usize) {
    unsafe {
        let raw = buf.as_ptr() as *const u8;
        let dw_type = u32::from_le_bytes(std::slice::from_raw_parts(raw, 4).try_into().unwrap());
        if dw_type != 2 {
            return; // 不是 RIM_TYPEHID
        }
        let dw_size_hid =
            u32::from_le_bytes(std::slice::from_raw_parts(raw.add(24), 4).try_into().unwrap()) as usize;
        let dw_count =
            u32::from_le_bytes(std::slice::from_raw_parts(raw.add(28), 4).try_into().unwrap()) as usize;
        if dw_size_hid == 0 || dw_count == 0 {
            return;
        }
        let base = raw.add(32);
        let hdev =
            usize::from_le_bytes(std::slice::from_raw_parts(raw.add(8), 8).try_into().unwrap()) as isize;

        first_seen(hdev);

        let data_all = std::slice::from_raw_parts(base, dw_size_hid * dw_count);

        // 动态量程（候选修复）：优先该设备 caps 的 LogicalMax，缺省回退写死常量
        let prep = prepared_map().get(&hdev).map(|p| &**p);
        let mut max_x = ASSUME_MAX_X as f64;
        let mut max_y = ASSUME_MAX_Y as f64;
        let mut max_p = ASSUME_MAX_P as f64;
        if let Some(pr) = prep {
            if let Some(m) = pr.cap_log_max(0x01, 0x30) {
                if m > 0 {
                    max_x = m as f64;
                }
            }
            if let Some(m) = pr.cap_log_max(0x01, 0x31) {
                if m > 0 {
                    max_y = m as f64;
                }
            }
            if let Some(m) = pr.cap_log_max(0x0D, 0x30) {
                if m > 0 {
                    max_p = m as f64;
                }
            }
        }

        let st = stats_map().entry(hdev).or_insert_with(DevStats::new);
        st.seq += dw_count as u64;
        st.sizes.insert(dw_size_hid);
        let prev_tip_start = st.prev_tip;

        let pointer_mode = POINTER_MODE.load(Ordering::Relaxed);
        let show_batch = dw_count > 1;
        let mut last_tip = st.prev_tip;
        let mut any_show = show_batch;

        for i in 0..dw_count {
            let data = &data_all[i * dw_size_hid..(i + 1) * dw_size_hid];

            let bf = byte_fields(data);
            let (sw, bx, by, bp) = match bf {
                Some(v) => v,
                None => {
                    st.n_short += 1;
                    continue;
                }
            };
            st.n_valid += 1;
            st.x_min = st.x_min.min(bx);
            st.x_max = st.x_max.max(bx);
            st.y_min = st.y_min.min(by);
            st.y_max = st.y_max.max(by);
            st.p_min = st.p_min.min(bp);
            st.p_max = st.p_max.max(bp);

            // HidP 参考解析：GX/GY 应与字节 x/y 同值，0D/30 应与字节压力同值
            let mut bad = false;
            if let Some(pr) = prep {
                let gx = pr.value(0x01, 0x30, data);
                let gy = pr.value(0x01, 0x31, data);
                let dz = pr.value(0x0D, 0x30, data);
                if let Some(v) = gx {
                    st.gx_min = st.gx_min.min(v as i64);
                    st.gx_max = st.gx_max.max(v as i64);
                    st.has_gxy = true;
                    if (bx as i64 - v as i64).abs() > 64 {
                        bad = true;
                    }
                }
                if let Some(v) = gy {
                    st.gy_min = st.gy_min.min(v as i64);
                    st.gy_max = st.gy_max.max(v as i64);
                    if (by as i64 - v as i64).abs() > 64 {
                        bad = true;
                    }
                }
                if let Some(v) = dz {
                    st.dz_min = st.dz_min.min(v as i64);
                    st.dz_max = st.dz_max.max(v as i64);
                    st.has_dz = true;
                    if (bp as i64 - v as i64).abs() > 64 {
                        bad = true;
                    }
                }
                if bad {
                    st.mismatch += 1;
                }
            }

            // 动态量程归一化 → 虚拟屏幕坐标 → 窗口客户区坐标。
            // 虚拟板的 GX/GY 是【全屏幕归一化】(0..caps_max ↔ 整个虚拟屏幕)，
            // 与 overlay（全屏画布）同构；调试窗口只是全屏的一小块，需减去客户区原点。
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f64;
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f64;
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64;
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64;
            let mut org = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(hwnd, &mut org);
            let scr_x = bx as f64 / max_x * vw + vx;
            let scr_y = by as f64 / max_y * vh + vy;
            let sx = (scr_x - org.x as f64) as i32;
            let sy = (scr_y - org.y as f64) as i32;
            let pnorm = (bp as f64 / max_p).clamp(0.0, 1.0);

            // 对照：WM_POINTER 报告的真实屏幕位置
            let px = PTR_X.load(Ordering::Relaxed);
            let py = PTR_Y.load(Ordering::Relaxed);
            let ptr_txt = if px != i32::MAX {
                format!(
                    " | ptr_scr=({},{}) Δ=({},{})",
                    px,
                    py,
                    px - scr_x as i32,
                    py - scr_y as i32
                )
            } else {
                String::new()
            };

            let tip = (sw & 0x05) != 0;
            let edge = tip != last_tip;
            last_tip = tip;

            if !pointer_mode && tip {
                app.update_title(pnorm as f32);
                app.pen(sx, sy, pnorm as f32, true);
            } else if !pointer_mode && !tip {
                app.pen(sx, sy, pnorm as f32, false);
            }

            let show = !pointer_mode && (any_show || edge || st.seq % PRINT_EVERY < dw_count as u64);
            if show {
                any_show = false;
                if i == 0 {
                    let mut hex = String::with_capacity(dw_size_hid.min(16) * 3);
                    for b in data.iter().take(dw_size_hid.min(16)) {
                        hex.push_str(&format!("{:02X} ", b));
                    }
                    println!(
                        "[0x{:X}] #{} len={} cnt={} total={} hex=[{}]",
                        hdev, st.seq, dw_size_hid, dw_count, total, hex
                    );
                    println!(
                        "   bytes: sw=0x{:02X} x={} y={} p={} tip={} -> scr=({},{}){}",
                        sw, bx, by, bp, tip, sx, sy, ptr_txt
                    );
                    if let Some(pr) = prep {
                        println!("   hidp:  {}", pr.probe(data));
                    }
                } else {
                    println!(
                        "   [批内#{}] bytes: sw=0x{:02X} x={} y={} p={}",
                        i, sw, bx, by, bp
                    );
                }
            }
        }

        st.prev_tip = last_tip;

        // 抬起沿 / 周期性 → 打印小结
        if !pointer_mode && ((prev_tip_start && !last_tip) || st.seq % STATS_EVERY < dw_count as u64) {
            if let Some(s) = stats_map().get(&hdev) {
                print_stats(hdev, s);
            }
        }
    }
}

// ── 窗口 ──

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
            let _ = GetRawInputData(
                hraw,
                RID_INPUT,
                None,
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            );
            if size > 0 {
                let mut buf = vec![0u64; (size as usize + 7) / 8];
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
            }
            LRESULT(0)
        }
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
            let pointer_id = (wparam.0 & 0xFFFF) as u32;
            let is_up = msg == WM_POINTERUP;
            let mut pen_info = std::mem::zeroed::<POINTER_PEN_INFO>();
            let mut info = std::mem::zeroed::<POINTER_INFO>();
            // 记录真实屏幕位置（对照用，任何模式都做）
            let (mut sx, mut sy, mut ok) = (0i32, 0i32, false);
            if GetPointerPenInfo(pointer_id, &mut pen_info).is_ok() {
                sx = pen_info.pointerInfo.ptPixelLocation.x;
                sy = pen_info.pointerInfo.ptPixelLocation.y;
                ok = true;
                let pf = pen_info.pointerInfo;
                let in_contact = pf.pointerFlags.0 & POINTER_FLAG_INCONTACT.0 != 0;
                if POINTER_MODE.load(Ordering::Relaxed) && (msg == WM_POINTERDOWN || in_contact) {
                    let mut pt = pf.ptPixelLocation;
                    let _ = ScreenToClient(hwnd, &mut pt);
                    let pressure = pen_info.pressure as f32 / 1024.0;
                    app.update_title(pressure);
                    app.pen(pt.x, pt.y, pressure, !is_up);
                }
            } else if GetPointerInfo(pointer_id, &mut info).is_ok() {
                sx = info.ptPixelLocation.x;
                sy = info.ptPixelLocation.y;
                ok = true;
                let in_contact = info.pointerFlags.0 & POINTER_FLAG_INCONTACT.0 != 0;
                if POINTER_MODE.load(Ordering::Relaxed) && (msg == WM_POINTERDOWN || in_contact) {
                    let mut pt = info.ptPixelLocation;
                    let _ = ScreenToClient(hwnd, &mut pt);
                    app.update_title(0.5);
                    app.pen(pt.x, pt.y, 0.5, !is_up);
                }
            }
            if ok {
                PTR_X.store(sx, Ordering::Relaxed);
                PTR_Y.store(sy, Ordering::Relaxed);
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
                app.clear();
                return LRESULT(0);
            }
            if key == b'M' as u16 {
                println!("── M 键重印映射快照 ──");
                print_mapping_snapshot();
                return LRESULT(0);
            }
            if key == b'P' as u16 {
                let now = !POINTER_MODE.load(Ordering::Relaxed);
                POINTER_MODE.store(now, Ordering::Relaxed);
                app.clear();
                let src = if now { "WM_POINTER（系统映射对照）" } else { "WM_INPUT（动态量程）" };
                set_title(hwnd, &format!("输入源: {} | P 切换 | C 清屏 | M 映射快照 | Esc 退出", src));
                println!("── 输入源切换为: {} ──", src);
                return LRESULT(0);
            }
            default_wndproc(Some(app), hwnd, msg, wparam, lparam)
                .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
        }
        _ => default_wndproc(Some(app), hwnd, msg, wparam, lparam)
            .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam)),
    }
}

/// 启动时枚举所有 raw input 设备并预加载 caps
fn enum_startup_devices() {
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
        println!("raw input 设备 ({}):", n);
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
            if ok != u32::MAX && d.dwType == RIM_TYPEHID {
                let hid = info.Anonymous.hid;
                println!(
                    "  HID hDev=0x{:X} VID=0x{:04X} PID=0x{:04X} UsagePage=0x{:04X} Usage=0x{:04X}",
                    d.hDevice.0 as usize, hid.dwVendorId, hid.dwProductId, hid.usUsagePage, hid.usUsage
                );
                // digitizer 相关集合：预加载 caps + 映射
                if hid.usUsagePage == 0x0D || (hid.usUsagePage == 0x01 && hid.usUsage == 0x02) {
                    first_seen(d.hDevice.0 as isize);
                }
            }
        }
        println!();
    }
}

fn main() -> windows::core::Result<()> {
    unsafe {
        println!("=== RAW HID 坐标偏移诊断（动态量程绘制 + 双源对照）===");
        println!(
            "overlay 写死假设: X 0..{}  Y 0..{}  压力 0..{}（仅作 caps 缺失回退）",
            ASSUME_MAX_X, ASSUME_MAX_Y, ASSUME_MAX_P
        );
        println!();
        print_mapping_snapshot();
        enum_startup_devices();

        // 让鼠标/笔都产生 WM_POINTER 消息（P 键对照模式用）
        let _ = EnableMouseInPointer(true);

        let class = register_window_class("RawHidDebug", Some(wnd_proc));
        let hwnd = create_window(
            class,
            "RAW HID 诊断 - WM_INPUT 动态量程绘制 | P 切换对照 | C 清屏 | M 映射快照 | Esc 退出",
        );

        let mut devices = [
            RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02, // Generic Desktop Mouse（鼠标模拟集合）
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

        println!("监听中…默认用 WM_INPUT+动态量程画笔迹；P 切 WM_POINTER 对照。");
        run_loop();

        let app_ptr = APP.swap(std::ptr::null_mut(), Ordering::SeqCst);
        drop(Box::from_raw(app_ptr));
        Ok(())
    }
}
