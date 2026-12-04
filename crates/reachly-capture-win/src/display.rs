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
    let adapter_devices = adapter_devices();
    let luid_by_monitor = monitor_luids()?;

    let mut ctx = EnumContext {
        displays: Vec::new(),
        error: None,
        adapter_devices,
        luid_by_monitor,
        warned_unknown_identity: false,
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
    /// GDI display device name (`\\.\DISPLAY1`) → what `EnumDisplayDevicesW` reports for it.
    adapter_devices: HashMap<String, AdapterDevice>,
    /// HMONITOR handle value → DXGI adapter LUID.
    luid_by_monitor: HashMap<isize, u64>,
    /// Whether the "insufficient monitor identity" warning was already emitted during this
    /// enumeration, so a multi-monitor desktop cannot flood the log.
    warned_unknown_identity: bool,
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

fn collect_display(hmonitor: HMONITOR, ctx: &mut EnumContext) -> Result<Display, CaptureError> {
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
    let is_virtual = match classify_display(&name, &ctx.adapter_devices) {
        MonitorClass::Virtual => true,
        MonitorClass::Physical => false,
        MonitorClass::Unknown => {
            if !ctx.warned_unknown_identity {
                let device = ctx.adapter_devices.get(&name.to_ascii_lowercase());
                warn!(
                    device = %name,
                    adapter = device.map_or("<unknown>", |device| device.friendly_name.as_str()),
                    monitor_device_id =
                        device.map_or("<unknown>", |device| device.monitor_device_id.as_str()),
                    "insufficient monitor identity; treating the display as physical"
                );
                ctx.warned_unknown_identity = true;
            }
            false
        }
    };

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

/// What `EnumDisplayDevicesW` reports for one GDI display device (`\\.\DISPLAY5`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AdapterDevice {
    /// Adapter friendly name, for example `Intel(R) UHD Graphics`.
    friendly_name: String,
    /// `DeviceID` of the monitor device attached to this display device, for example
    /// `MONITOR\<hardware id>\...`. Empty when the enumeration returns no monitor device.
    monitor_device_id: String,
}

/// GDI display device name (`\\.\DISPLAY1`) → its adapter and monitor device information.
///
/// `EnumDisplayDevicesW(NULL, i, ...)` enumerates display adapters, and the `DeviceName` it
/// returns is the same GDI display device name (`\\.\DISPLAY5`) that `MONITORINFOEXW.szDevice`
/// carries, so exact name matching is the only reliable way to associate an `HMONITOR` with its
/// adapter. Every display device is mapped, not only the ones currently attached to the desktop.
/// A duplicate device name keeps the first mapping and logs a warning.
fn adapter_devices() -> HashMap<String, AdapterDevice> {
    let mut devices = HashMap::new();
    let mut index = 0u32;
    loop {
        let mut adapter = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: adapter.cb is set to the struct size as the API requires; a null lpDevice asks
        // for the display adapter list, and the API only writes into `adapter`.
        let ok = unsafe { EnumDisplayDevicesW(PCWSTR::null(), index, &raw mut adapter, 0) };
        if !ok.as_bool() {
            break;
        }
        let device_name = utf16z_to_string(&adapter.DeviceName);
        if device_name.is_empty() {
            debug!(
                adapter = index,
                "display adapter has an empty device name; skipping adapter"
            );
            index += 1;
            continue;
        }
        let friendly_name = utf16z_to_string(&adapter.DeviceString);
        if friendly_name.is_empty() {
            warn!(
                device = %device_name,
                "display adapter has an empty friendly name; the monitor device id will decide classification"
            );
        }
        let monitor_device_id = monitor_device_id(&device_name);
        match devices.entry(device_name.to_ascii_lowercase()) {
            Entry::Vacant(entry) => {
                entry.insert(AdapterDevice {
                    friendly_name,
                    monitor_device_id,
                });
            }
            Entry::Occupied(_) => warn!(
                device = %device_name,
                "duplicate display device name; keeping the first adapter description"
            ),
        }
        index += 1;
    }
    devices
}

/// `DeviceID` of the first monitor device attached to the given GDI display device.
///
/// Returns an empty string when the display device has no monitor attached or the enumeration
/// fails; classification then falls back to the adapter friendly name.
fn monitor_device_id(device_name: &str) -> String {
    let mut device_name_wide: Vec<u16> = device_name.encode_utf16().collect();
    device_name_wide.push(0);
    let mut monitor = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: monitor.cb is set to the struct size as the API requires; the device name buffer is
    // null-terminated and outlives the call, and the API only writes into `monitor`.
    let ok =
        unsafe { EnumDisplayDevicesW(PCWSTR(device_name_wide.as_ptr()), 0, &raw mut monitor, 0) };
    if !ok.as_bool() {
        debug!(
            device = %device_name,
            "no monitor device attached to this display device"
        );
        return String::new();
    }
    utf16z_to_string(&monitor.DeviceID)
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

/// Outcome of classifying a monitor from the identity Windows reports for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MonitorClass {
    Physical,
    Virtual,
    /// Neither the monitor device id nor the adapter friendly name identifies the monitor;
    /// callers must treat it as physical and warn once.
    Unknown,
}

/// Classify a monitor by its monitor device id first, then by the adapter friendly name.
///
/// The monitor device id is authoritative: a physical panel can sit behind a display adapter
/// whose friendly name looks virtual (for example a virtual/mirroring adapter passing through a
/// real panel's EDID), so `MONITOR\...` / `DISPLAY\...` wins over any name heuristic. The adapter
/// friendly name only decides when Windows exposes no monitor device id.
fn classify_monitor(monitor_device_id: &str, adapter_friendly_name: &str) -> MonitorClass {
    if has_physical_monitor_device_id(monitor_device_id) {
        MonitorClass::Physical
    } else if is_virtual_monitor_name(adapter_friendly_name) {
        MonitorClass::Virtual
    } else {
        MonitorClass::Unknown
    }
}

/// Whether a monitor device id identifies a physical monitor.
///
/// Windows reports PnP monitor ids as `MONITOR\<hardware id>\<class guid>\<instance>`; some
/// drivers expose their monitor device as `DISPLAY\...` instead. Both are physical evidence.
fn has_physical_monitor_device_id(device_id: &str) -> bool {
    let device_id = device_id.trim().to_ascii_uppercase();
    device_id.starts_with(r"MONITOR\") || device_id.starts_with(r"DISPLAY\")
}

/// Classify the display identified by its GDI device name (`\\.\DISPLAY5`).
fn classify_display(name: &str, adapter_devices: &HashMap<String, AdapterDevice>) -> MonitorClass {
    match adapter_devices.get(&name.to_ascii_lowercase()) {
        Some(device) => classify_monitor(&device.monitor_device_id, &device.friendly_name),
        None => MonitorClass::Unknown,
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

    fn adapter_device(friendly_name: &str, monitor_device_id: &str) -> AdapterDevice {
        AdapterDevice {
            friendly_name: friendly_name.to_string(),
            monitor_device_id: monitor_device_id.to_string(),
        }
    }

    fn adapter_devices() -> HashMap<String, AdapterDevice> {
        HashMap::from([
            (
                r"\\.\display1".to_string(),
                adapter_device(
                    "Intel(R) UHD Graphics",
                    r"MONITOR\ACME0001\{4d36e96e-e325-11ce-bfc1-08002be10318}\0000",
                ),
            ),
            (
                r"\\.\display2".to_string(),
                adapter_device("GameViewer Virtual Display Adapter", ""),
            ),
            (
                r"\\.\display3".to_string(),
                adapter_device(
                    "GameViewer Virtual Display Adapter",
                    r"MONITOR\ACME0001\{4d36e96e-e325-11ce-bfc1-08002be10318}\0002",
                ),
            ),
            (
                r"\\.\display4".to_string(),
                adapter_device("OrayIddDriver Device", ""),
            ),
            (
                r"\\.\display5".to_string(),
                adapter_device("Intel(R) UHD Graphics", r"DISPLAY\INTEL_DISPLAY\0001"),
            ),
            (
                r"\\.\display6".to_string(),
                adapter_device("Intel(R) UHD Graphics", ""),
            ),
        ])
    }

    #[test]
    fn virtual_adapter_without_monitor_device_id_is_virtual() {
        let devices = adapter_devices();
        assert_eq!(
            classify_display(r"\\.\DISPLAY2", &devices),
            MonitorClass::Virtual
        );
        assert_eq!(
            classify_display(r"\\.\DISPLAY4", &devices),
            MonitorClass::Virtual
        );
    }

    #[test]
    fn monitor_device_id_is_physical_even_when_adapter_name_says_virtual() {
        // A physical panel whose EDID shows up behind an adapter named "GameViewer Virtual ..."
        // must stay physical; the brand name alone must not classify it as virtual.
        let devices = adapter_devices();
        assert_eq!(
            classify_display(r"\\.\DISPLAY3", &devices),
            MonitorClass::Physical
        );
    }

    #[test]
    fn monitor_device_id_classifies_physical_display() {
        let devices = adapter_devices();
        assert_eq!(
            classify_display(r"\\.\DISPLAY1", &devices),
            MonitorClass::Physical
        );
    }

    #[test]
    fn display_prefixed_monitor_device_id_is_physical() {
        let devices = adapter_devices();
        assert_eq!(
            classify_display(r"\\.\DISPLAY5", &devices),
            MonitorClass::Physical
        );
    }

    #[test]
    fn missing_monitor_device_id_with_neutral_adapter_is_unknown() {
        let devices = adapter_devices();
        assert_eq!(
            classify_display(r"\\.\DISPLAY6", &devices),
            MonitorClass::Unknown
        );
    }

    #[test]
    fn unmapped_display_is_unknown() {
        assert_eq!(
            classify_display(r"\\.\DISPLAY9", &adapter_devices()),
            MonitorClass::Unknown
        );
    }

    #[test]
    fn display_matching_is_case_insensitive() {
        let devices = adapter_devices();
        assert_eq!(
            classify_display(r"\\.\display2", &devices),
            MonitorClass::Virtual
        );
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
