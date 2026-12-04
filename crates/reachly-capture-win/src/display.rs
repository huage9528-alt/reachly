use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::mem::size_of;

use tracing::{debug, warn};
use windows::Win32::Foundation::{E_ACCESSDENIED, LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetProcessDpiAwareness, PROCESS_DPI_UNAWARE,
    PROCESS_PER_MONITOR_DPI_AWARE, PROCESS_SYSTEM_DPI_AWARE, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{BOOL, Error as WinError, PCWSTR};

use crate::error::CaptureError;

/// Identifier of a monitor inside the current process.
///
/// Stores the raw `HMONITOR` value. `HMONITOR` is a pointer-sized handle (64-bit on 64-bit
/// Windows), so it is kept as `usize` rather than truncated to 32 bits. The value is only valid
/// while this process owns the desktop it was enumerated on; Task 2 must cast it back with
/// `HMONITOR(self.0 as _)` and validate the resulting handle before using it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct DisplayId(pub usize);

/// A monitor currently attached to the desktop and available as a capture source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
    pub id: DisplayId,
    pub name: String,
    /// Monitor width in physical pixels.
    ///
    /// Physical only when the process declared DPI awareness before enumeration; see
    /// [`init_process_dpi_awareness`].
    pub width: u32,
    /// Monitor height in physical pixels.
    ///
    /// Physical only when the process declared DPI awareness before enumeration; see
    /// [`init_process_dpi_awareness`].
    pub height: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
    /// DXGI adapter LUID of the monitor: `(HighPart as u64) << 32 | LowPart`.
    ///
    /// `0` means the owning adapter could not be determined because the monitor matched no DXGI
    /// output. Task 2 must fall back to the default D3D11 device in that case.
    pub adapter_luid: u64,
}

const VIRTUAL_HINTS: &[&str] = &[
    "virtual",
    "idd",
    "oray",
    "gameviewer",
    "parsec",
    "usbmmidd",
    "spacedesk",
];

/// 判断显示器设备名是否属于已知的虚拟显示适配器。
/// 通过设备友好名做启发式判断——这是唯一可移植的信号（宽高与外接状态都可能伪装有物理屏）。
pub fn is_virtual_monitor_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_HINTS.iter().any(|hint| lower.contains(hint))
}

/// 选一个默认采集目标：优先主显示器，其次第一个非虚拟，最后退回第一个。
pub fn pick_default_display(displays: &[Display]) -> Option<&Display> {
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.first())
}

/// Declare the process as per-monitor-v2 DPI aware so display metrics are physical pixels.
///
/// Must be called before [`enumerate_displays`] (and before any other DPI-sensitive user32 call).
/// A DPI-unaware process gets DPI-virtualized `GetMonitorInfoW` rectangles: on a 1920×1200 panel
/// at 150% scaling it would see 1280×800 and disagree with the physical pixels produced by WGC.
///
/// Idempotent: when the process DPI awareness is already set the API fails with
/// `ERROR_ACCESS_DENIED`, which is treated as success, so repeated calls are safe.
pub fn init_process_dpi_awareness() -> Result<(), CaptureError> {
    // SAFETY: SetProcessDpiAwarenessContext only reads the supplied context and changes
    // process-wide state; it has no pointer preconditions.
    match unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
        Ok(()) => Ok(()),
        // ERROR_ACCESS_DENIED means process DPI awareness was already set; the windows crate
        // surfaces the failing BOOL as the mapped GetLastError HRESULT.
        Err(err) if err.code() == E_ACCESSDENIED => Ok(()),
        Err(err) => Err(CaptureError::Win32 {
            context: "SetProcessDpiAwarenessContext",
            hr: err.code().0,
        }),
    }
}

/// 重新读取显示器当前的物理像素尺寸。
///
/// 分辨率可能在 [`enumerate_displays`] 之后被改变；采集层每取一帧都要用它判断是否需要重建
/// WGC 会话。显示器已被移除时返回 `Win32` 错误，调用方可以忽略并等待 item 的 `Closed` 事件。
pub fn current_monitor_size(display: &Display) -> Result<(u32, u32), CaptureError> {
    if display.id.0 == 0 {
        return Err(CaptureError::Win32 {
            context: "DisplayId holds a null HMONITOR",
            hr: 0,
        });
    }
    let monitor = HMONITOR(display.id.0 as _);
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a correctly sized MONITORINFO out-parameter for `monitor`; the call only
    // reads the handle and writes the struct.
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return Err(CaptureError::Win32 {
            context: "GetMonitorInfoW (current size)",
            hr: WinError::from_thread().code().0,
        });
    }
    let width = (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32;
    let height = (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32;
    Ok((width, height))
}

/// 枚举当前交互式桌面上所有活动显示器，主屏排在最前。
///
/// **调用前必须先调用 [`init_process_dpi_awareness`]**，否则 `GetMonitorInfoW` 返回的是 DPI
/// 虚拟化后的逻辑像素（例如 1920×1200 @150% 的面板会变成 1280×800），与 WGC 捕获到的物理
/// 像素帧尺寸不一致。`width` / `height` 的语义始终是物理像素。
pub fn enumerate_displays() -> Result<Vec<Display>, CaptureError> {
    log_dpi_awareness();
    let adapter_names = adapter_friendly_names();
    let luid_by_monitor = monitor_luids()?;

    let mut ctx = EnumContext {
        displays: Vec::new(),
        error: None,
        adapter_names,
        luid_by_monitor,
    };

    let ctx_ptr: *mut EnumContext = &raw mut ctx;
    // SAFETY: EnumDisplayMonitors enumerates monitors of the desktop this process is attached
    // to. `ctx` outlives the synchronous call, and the LPARAM we pass is a pointer to it that
    // the callback only dereferences during the call.
    let ok = unsafe {
        EnumDisplayMonitors(None, None, Some(monitor_callback), LPARAM(ctx_ptr as isize))
    }
    .as_bool();
    // Read the last error before any other Win32 call can overwrite it. It only matters when
    // EnumDisplayMonitors failed on its own, but reading it here keeps the failure snapshot
    // adjacent to the call.
    let last_error_hr = WinError::from_thread().code().0;
    resolve_enum_result(ok, last_error_hr, ctx.error.take())?;
    if ctx.displays.is_empty() {
        return Err(CaptureError::NoDisplays);
    }

    // Primary first, driver enumeration order otherwise.
    ctx.displays.sort_by_key(|display| !display.is_primary);
    Ok(ctx.displays)
}

/// Decide the result of `EnumDisplayMonitors` from its return value and the callback error.
///
/// The callback returns `FALSE` to abort enumeration, which also makes `EnumDisplayMonitors`
/// return `FALSE`. The callback error must therefore be checked first, otherwise the real
/// failure (for example `GetMonitorInfoW`) would be replaced by a generic
/// `EnumDisplayMonitors` error carrying a meaningless `GetLastError` value.
fn resolve_enum_result(
    ok: bool,
    last_error_hr: i32,
    callback_error: Option<CaptureError>,
) -> Result<(), CaptureError> {
    if let Some(err) = callback_error {
        return Err(err);
    }
    if ok {
        Ok(())
    } else {
        Err(CaptureError::Win32 {
            context: "EnumDisplayMonitors",
            hr: last_error_hr,
        })
    }
}

struct EnumContext {
    displays: Vec<Display>,
    error: Option<CaptureError>,
    /// Adapter display device name (`\\.\DISPLAY1`) → adapter friendly name (`OrayIddDriver Device`).
    adapter_names: HashMap<String, String>,
    /// HMONITOR handle value → DXGI adapter LUID.
    luid_by_monitor: HashMap<isize, u64>,
}

unsafe extern "system" fn monitor_callback(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: EnumDisplayMonitors passes back the LPARAM supplied by `enumerate_displays`,
    // which points at an EnumContext that stays alive and exclusively borrowed for the whole
    // synchronous enumeration on this thread.
    let ctx = unsafe { &mut *(data.0 as *mut EnumContext) };
    match collect_display(hmonitor, ctx) {
        Ok(display) => {
            ctx.displays.push(display);
            BOOL(1)
        }
        Err(err) => {
            ctx.error = Some(err);
            BOOL(0)
        }
    }
}

fn collect_display(hmonitor: HMONITOR, ctx: &EnumContext) -> Result<Display, CaptureError> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let info_ptr: *mut MONITORINFO = (&raw mut info).cast::<MONITORINFO>();
    // SAFETY: `info` is a zero-initialized MONITORINFOEXW with cbSize set, and its first field
    // is a MONITORINFO, which is the layout GetMonitorInfoW expects for a monitor info pointer.
    let ok = unsafe { GetMonitorInfoW(hmonitor, info_ptr) };
    if !ok.as_bool() {
        return Err(CaptureError::Win32 {
            context: "GetMonitorInfoW",
            hr: WinError::from_thread().code().0,
        });
    }

    let name = utf16z_to_string(&info.szDevice);
    let is_primary = info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
    let width = (info.monitorInfo.rcMonitor.right - info.monitorInfo.rcMonitor.left).max(0) as u32;
    let height = (info.monitorInfo.rcMonitor.bottom - info.monitorInfo.rcMonitor.top).max(0) as u32;
    let is_virtual = is_virtual_display(&name, &ctx.adapter_names);

    let adapter_luid = ctx.luid_by_monitor.get(&(hmonitor.0 as isize)).copied();
    if adapter_luid.is_none() {
        debug!(device = %name, "no DXGI adapter LUID matched this monitor; using 0");
    }

    Ok(Display {
        id: DisplayId(hmonitor.0 as usize),
        name,
        width,
        height,
        is_primary,
        is_virtual,
        adapter_luid: adapter_luid.unwrap_or_default(),
    })
}

/// Display device name (`\\.\DISPLAY1`) → adapter friendly name (`OrayIddDriver Device`).
///
/// Every display device is mapped, not only the ones currently attached to the desktop, so the
/// friendly name is still available if a virtual adapter's monitor gets attached later. A
/// duplicate device name keeps the first mapping and logs a warning; an empty friendly name is
/// treated as unknown and left out of the map so classification falls back to the device name.
fn adapter_friendly_names() -> HashMap<String, String> {
    let mut names = HashMap::new();
    let mut index = 0u32;
    loop {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: device.cb is set to the struct size as the API requires; a null lpDevice asks
        // for the display adapter list, and the API only writes into `device`.
        let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &raw mut device, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16z_to_string(&device.DeviceName);
        if !device_name.is_empty() {
            let friendly_name = utf16z_to_string(&device.DeviceString);
            if friendly_name.is_empty() {
                warn!(
                    device = %device_name,
                    "display adapter has an empty friendly name; classification will fall back to the device name"
                );
            } else {
                match names.entry(device_name.to_ascii_lowercase()) {
                    Entry::Vacant(entry) => {
                        entry.insert(friendly_name);
                    }
                    Entry::Occupied(_) => warn!(
                        device = %device_name,
                        "duplicate display device name; keeping the first adapter friendly name"
                    ),
                }
            }
        }
        index += 1;
    }
    names
}

/// HMONITOR handle value → DXGI adapter LUID for every output exposed by DXGI.
fn monitor_luids() -> Result<HashMap<isize, u64>, CaptureError> {
    // SAFETY: CreateDXGIFactory1 initializes the returned factory itself and has no other
    // preconditions.
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|err| CaptureError::Win32 {
            context: "CreateDXGIFactory1",
            hr: err.code().0,
        })?;

    let mut luids = HashMap::new();
    let mut adapter_index = 0u32;
    loop {
        // SAFETY: EnumAdapters1 returns a new adapter reference or an error; the returned
        // interface is owned by us.
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(err) => {
                warn!(
                    context = "IDXGIFactory1::EnumAdapters1",
                    adapter = adapter_index,
                    hr = %format!("{:#x}", err.code().0),
                    error = %err.message(),
                    "unexpected DXGI error; stopping adapter enumeration"
                );
                break;
            }
        };
        // SAFETY: GetDesc1 writes the descriptor into the provided out-parameter owned by the
        // windows crate and cannot fail for a valid adapter.
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(desc) => desc,
            Err(err) => {
                debug!(
                    hr = err.code().0,
                    adapter = adapter_index,
                    "GetDesc1 failed; skipping adapter"
                );
                adapter_index += 1;
                continue;
            }
        };
        let luid = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
            | u64::from(desc.AdapterLuid.LowPart);

        let mut output_index = 0u32;
        loop {
            // SAFETY: EnumOutputs returns a new output reference or an error; the returned
            // interface is owned by us.
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => {
                    warn!(
                        context = "IDXGIAdapter1::EnumOutputs",
                        adapter = adapter_index,
                        output = output_index,
                        hr = %format!("{:#x}", err.code().0),
                        error = %err.message(),
                        "unexpected DXGI error; skipping the remaining outputs of this adapter"
                    );
                    break;
                }
            };
            // SAFETY: GetDesc writes the descriptor into the provided out-parameter owned by the
            // windows crate and cannot fail for a valid output.
            match unsafe { output.GetDesc() } {
                Ok(output_desc) => {
                    luids.insert(output_desc.Monitor.0 as isize, luid);
                }
                Err(err) => debug!(
                    hr = err.code().0,
                    adapter = adapter_index,
                    output = output_index,
                    "IDXGIOutput::GetDesc failed; skipping output"
                ),
            }
            output_index += 1;
        }
        adapter_index += 1;
    }
    Ok(luids)
}

/// Classify a monitor by the friendly name of the adapter that drives it.
///
/// The GDI device name alone (`\\.\DISPLAY3`) never reveals whether the adapter is virtual, so
/// the adapter friendly name from `EnumDisplayDevicesW` is authoritative. Only when no mapping
/// exists does the raw device name get classified, with a debug log so the fallback is visible.
fn is_virtual_display(name: &str, adapter_names: &HashMap<String, String>) -> bool {
    match adapter_names.get(&name.to_ascii_lowercase()) {
        Some(friendly_name) => is_virtual_monitor_name(friendly_name),
        None => {
            debug!(
                device = %name,
                "no adapter friendly name matched this monitor; classifying by device name"
            );
            is_virtual_monitor_name(name)
        }
    }
}

/// Log the current process DPI awareness; enumeration still works when the query fails.
fn log_dpi_awareness() {
    // SAFETY: GetProcessDpiAwareness with a null process handle queries the current process and
    // writes only into the out-parameter owned by the windows crate.
    match unsafe { GetProcessDpiAwareness(None) } {
        Ok(awareness) => {
            let label = if awareness == PROCESS_PER_MONITOR_DPI_AWARE {
                "per-monitor-aware"
            } else if awareness == PROCESS_SYSTEM_DPI_AWARE {
                "system-aware"
            } else if awareness == PROCESS_DPI_UNAWARE {
                "unaware"
            } else {
                "unknown"
            };
            debug!(
                dpi_awareness = label,
                "process DPI awareness before display enumeration"
            );
        }
        Err(err) => debug!(
            hr = err.code().0,
            "could not query process DPI awareness; display metrics may be logical pixels"
        ),
    }
}

fn utf16z_to_string(buffer: &[u16]) -> String {
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapters() -> HashMap<String, String> {
        HashMap::from([
            (
                r"\\.\display1".to_string(),
                "Intel(R) UHD Graphics".to_string(),
            ),
            (
                r"\\.\display5".to_string(),
                "GameViewer Virtual Display Adapter".to_string(),
            ),
            (
                r"\\.\display15".to_string(),
                "OrayIddDriver Device".to_string(),
            ),
        ])
    }

    #[test]
    fn adapter_friendly_name_classifies_virtual_displays() {
        let adapters = adapters();
        assert!(is_virtual_display(r"\\.\DISPLAY5", &adapters));
        assert!(is_virtual_display(r"\\.\DISPLAY15", &adapters));
    }

    #[test]
    fn adapter_friendly_name_classifies_physical_display() {
        assert!(!is_virtual_display(r"\\.\DISPLAY1", &adapters()));
    }

    #[test]
    fn unmapped_display_falls_back_to_device_name() {
        let adapters = HashMap::new();
        assert!(!is_virtual_display(r"\\.\DISPLAY1", &adapters));
        assert!(is_virtual_display("OrayIddDriver Device", &adapters));
    }

    #[test]
    fn dpi_awareness_initialization_is_idempotent() {
        assert!(
            init_process_dpi_awareness().is_ok(),
            "first DPI awareness call must succeed"
        );
        assert!(
            init_process_dpi_awareness().is_ok(),
            "second DPI awareness call must be treated as already set"
        );
    }

    fn win32_parts(error: CaptureError) -> (&'static str, i32) {
        match error {
            CaptureError::Win32 { context, hr } => (context, hr),
            other => panic!("expected Win32 error, got {other:?}"),
        }
    }

    #[test]
    fn callback_error_wins_over_enumeration_failure() {
        let callback_error = CaptureError::Win32 {
            context: "GetMonitorInfoW",
            hr: 87,
        };
        let error = resolve_enum_result(false, 0, Some(callback_error))
            .expect_err("callback error must be returned");
        assert_eq!(win32_parts(error), ("GetMonitorInfoW", 87));
    }

    #[test]
    fn enumeration_success_without_callback_error_is_ok() {
        assert!(resolve_enum_result(true, 0, None).is_ok());
    }

    #[test]
    fn enumeration_failure_without_callback_error_uses_last_error() {
        let error = resolve_enum_result(false, 0x57, None)
            .expect_err("EnumDisplayMonitors failure must be returned");
        assert_eq!(win32_parts(error), ("EnumDisplayMonitors", 0x57));
    }
}
