# wAPItry

Windows 数位板/笔输入 API 试验场（Rust + `windows-rs`）。用一组小而独立的可执行文件，
对比测试 Windows 上获取数位笔输入的几种方式：WM_POINTER、Raw Input (WM_INPUT) 手工解析 HID 报告，
以及全屏透明涂鸦 overlay 的工程化组合（ULW 合成 + ink-stroke-modeler 笔迹美化）。

## 构建 / 运行

```bash
cargo build --release
cargo run --bin <名字>     # 见下表
```

依赖：`libcairo-2.dll`（画笔迹用，自动在 Rnote 安装目录 / MSYS2 里找；找不到会回退自绘软边线）。

## 各脚本作用

| 运行名 | 源文件 | 作用 |
|---|---|---|
| `wm_pointer_test` | `src/bin/wm_pointer_test.rs` | **WM_POINTER 方式**涂鸦。`EnableMouseInPointer` 后处理 `WM_POINTERDOWN/UPDATE/UP`，`GetPointerPenInfo` 取压力。坐标由系统换算好，天然跟随驱动的板→屏映射 |
| `raw_hid_test` | `src/bin/raw_hid_test.rs` | **Raw HID 方式**涂鸦（普通窗口）。注册 Digitizer 收 WM_INPUT，字节级解析 `[rid][sw][x:2][y:2][p:2]`，HidP 解析作对照。按键 1-4 可切换坐标逻辑范围假设 |
| `raw_hid_debug` | `src/bin/raw_hid_debug.rs` | **偏移诊断工具**（带绘制 + 双源对照）。启动打印设备清单/value caps 真实量程/`GetPointerDeviceRects` 驱动映射/显示器布局；默认按「动态量程」画笔迹并与 WM_POINTER 数值对照（Δ）；P 切换绘制源、C 清屏、M 重印映射快照 |
| `raw_input_trans_draw` | `src/bin/raw_input_trans_draw.rs` | **全屏透明涂鸦 overlay（原版）**。单层 WS_EX_LAYERED + UpdateLayeredWindow(alpha) 合成；WM_INPUT 收笔，ink-stroke-modeler 平滑后转可变宽度轮廓（cairo 抗锯齿）；笔到拦截、笔离 500ms 恢复穿透。⚠ 坐标归一化写死 25400x15875 |
| `raw_input_trans_draw_dbg` | `src/bin/raw_input_trans_draw_dbg.rs` | 同上，但为**动态量程修复版**：按 hDevice 缓存 preparsed data，从 HID value caps 读 GX/GY/压力 LogicalMax 归一化（caps 不可用回退旧常量），控制台打印设备量程与落笔换算结果 |

共享代码在 `src/common.rs`：内存位图 `Canvas`、透明 overlay 画布 `OverlayCanvas`
（32bit BGRA DIB 绑定 cairo surface）、cairo 动态加载器、窗口注册/创建/穿透切换等。

## 关键调试结论（2026-08 偏移事件）

- XP-Pen 驱动组件静默更新后，系统多出虚拟数位板 `VID_00FF/PID_BACC`
  （根枚举集合 `hid&Col03/Col04`），笔的 WM_INPUT 报告整体改道到它那里；
- 该虚拟板的坐标系是**全屏幕归一化的 0..32767²**（物理板仍是 25400x15875），
  写死量程的 overlay 因此越往右下偏得越多，WM_POINTER 不受影响；
- 修复方案 = 按 `hDevice` 从 preparsed data 的 value caps 动态取量程归一化，
  已用 `raw_hid_debug` 与 WM_POINTER 对照验证（偏差 ≤7px）；
- 遗留风险：报告字段布局重排会使字节解析失效（可改走 HidP 解析）；
  多显示器时"32767=整个虚拟屏幕"的假设可能不再成立（可改用 GetPointerDeviceRects 的显示矩形）。
