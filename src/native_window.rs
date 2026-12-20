//! Win32 integration for the Slint host window. Keep the OS frame and own the folder dialog.
use crate::diag;
use crate::error::{GfmError, Result};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::{WinitWindowAccessor, winit::window::Theme};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog,
    IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::core::{HRESULT, PCWSTR, w};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererPreference {
    Auto,
    FemtoVG,
    Software,
}

impl RendererPreference {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "femtovg" | "gl" => Some(Self::FemtoVG),
            "software" | "sw" => Some(Self::Software),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::FemtoVG => "femtovg",
            Self::Software => "software",
        }
    }

    pub fn from_ui_index(idx: i32) -> Self {
        match idx {
            1 => Self::FemtoVG,
            2 => Self::Software,
            _ => Self::Auto,
        }
    }

    pub fn to_ui_index(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::FemtoVG => 1,
            Self::Software => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedRenderer {
    FemtoVG,
    Software,
}

impl SelectedRenderer {
    pub fn as_slint_name(self) -> &'static str {
        match self {
            Self::FemtoVG => "femtovg",
            Self::Software => "software",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::FemtoVG => "硬件渲染 (femtovg)",
            Self::Software => "软件渲染 (software)",
        }
    }
}

pub fn resolve_renderer(
    cli_or_env: Option<RendererPreference>,
    slint_backend_env: Option<&str>,
    db_pref: Option<RendererPreference>,
    is_rdp: bool,
    gpu_adapters: &[String],
    has_pending_ui_init: bool,
) -> (RendererPreference, SelectedRenderer, &'static str) {
    let slint_pref = slint_backend_env.and_then(|v| {
        let low = v.trim().to_ascii_lowercase();
        if low.contains("software") || low == "sw" || low.ends_with("-sw") {
            Some(RendererPreference::Software)
        } else if low.contains("femtovg") || low == "gl" || low.ends_with("-gl") {
            Some(RendererPreference::FemtoVG)
        } else {
            None
        }
    });

    let effective_pref = cli_or_env
        .or(slint_pref)
        .or(db_pref)
        .unwrap_or(RendererPreference::Auto);

    match effective_pref {
        RendererPreference::FemtoVG => {
            (effective_pref, SelectedRenderer::FemtoVG, "由命令行/环境/设置指定硬件渲染 (femtovg)")
        }
        RendererPreference::Software => {
            (effective_pref, SelectedRenderer::Software, "由命令行/环境/设置指定软件渲染 (software)")
        }
        RendererPreference::Auto => {
            if is_rdp {
                (
                    RendererPreference::Auto,
                    SelectedRenderer::Software,
                    "检测到远程桌面会话 (RDP)，自动使用软件渲染",
                )
            } else if diag::is_software_display_adapter(gpu_adapters) {
                (
                    RendererPreference::Auto,
                    SelectedRenderer::Software,
                    "检测到基础/软件显示适配器，自动使用软件渲染",
                )
            } else if has_pending_ui_init {
                (
                    RendererPreference::Auto,
                    SelectedRenderer::Software,
                    "上次硬件渲染初始化未完成（可能发生显卡/OpenGL 崩溃），本次自动回退软件渲染",
                )
            } else {
                (
                    RendererPreference::Auto,
                    SelectedRenderer::FemtoVG,
                    "自动选择硬件渲染 (femtovg)",
                )
            }
        }
    }
}

pub(crate) fn select_backend(renderer: SelectedRenderer) -> std::result::Result<(), slint::PlatformError> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(renderer.as_slint_name().into())
        .with_winit_window_attributes_hook(|attrs| {
            if high_contrast() { attrs } else { attrs.with_theme(Some(Theme::Light)) }
        })
        .select()
}

fn hwnd(window: &impl HasWindowHandle) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

fn is_dark_surface(color: slint::Color) -> bool {
    (color.red() as u32) + (color.green() as u32) + (color.blue() as u32) < 300
}

fn apply_caption_colors(hwnd: HWND, native: &slint::winit_030::winit::window::Window, background: slint::Color, text: slint::Color) {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DwmSetWindowAttribute,
    };

    // Keep winit's own chrome theme in sync (covers Windows 10 where DWMWA_CAPTION_COLOR is unsupported).
    native.set_theme(Some(if is_dark_surface(background) { Theme::Dark } else { Theme::Light }));
    if high_contrast() { return; }
    let colorref = |color: slint::Color| u32::from_le_bytes([color.red(), color.green(), color.blue(), 0]);
    let bg = colorref(background);
    let fg = colorref(text);
    let size = std::mem::size_of::<u32>() as u32;
    unsafe {
        // Windows 11 supports explicit caption colors. If unsupported, keep the winit theme.
        if DwmSetWindowAttribute(hwnd.0, DWMWA_CAPTION_COLOR as u32, (&bg as *const u32).cast(), size) >= 0 {
            let _ = DwmSetWindowAttribute(hwnd.0, DWMWA_TEXT_COLOR as u32, (&fg as *const u32).cast(), size);
        }
    }
}

pub(crate) async fn configure_window(window: &slint::Window, background: slint::Color, text: slint::Color) -> bool {
    let Ok(native) = window.winit_window().await else { return false };
    let Some(hwnd) = hwnd(native.as_ref()) else { return true };
    fit_initial_window(&native, hwnd);
    apply_caption_colors(hwnd, native.as_ref(), background, text);
    true
}

/// 主题切换时动态刷新标题栏（DWM caption colors + winit chrome theme），不重新适配窗口大小。
pub(crate) async fn refresh_caption_colors(window: &slint::Window, background: slint::Color, text: slint::Color) -> bool {
    let Ok(native) = window.winit_window().await else { return false };
    let Some(hwnd) = hwnd(native.as_ref()) else { return true };
    apply_caption_colors(hwnd, native.as_ref(), background, text);
    true
}

fn fit_initial_window(native: &slint::winit_030::winit::window::Window, hwnd: HWND) {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };

    let monitor = unsafe { MonitorFromWindow(hwnd.0, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        let area = info.rcWork;
        let size = native.outer_size();
        if size.width > (area.right - area.left) as u32 || size.height > (area.bottom - area.top) as u32 {
            native.set_maximized(true);
        }
    }
}

fn high_contrast() -> bool {
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};

    let mut state = HIGHCONTRASTW { cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    unsafe {
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, state.cbSize, (&mut state as *mut HIGHCONTRASTW).cast(), 0) != 0
            && state.dwFlags & HCF_HIGHCONTRASTON != 0
    }
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        // Both S_OK and S_FALSE from CoInitializeEx require a matching uninitialize.
        unsafe { CoUninitialize() };
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FolderPurpose {
    Repository,
    ScanRoot,
}

pub(crate) fn choose_folder(window: &slint::Window, purpose: FolderPurpose) -> Result<Option<String>> {
    let handle = window.window_handle();
    let owner = hwnd(&handle).ok_or_else(|| GfmError::Config("无法获取文件夹选择器的主窗口".into()))?;
    let error = |e: windows::core::Error| GfmError::Config(format!("文件夹选择失败（{:#010X}）", e.code().0 as u32));
    let title = match purpose {
        FolderPurpose::Repository => w!("选择 Git 仓库工作目录"),
        FolderPurpose::ScanRoot => w!("选择要扫描的根目录"),
    };
    // The dialog and its COM objects only live on the GUI thread. Show runs a native modal loop.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok().map_err(error)?;
        let _apartment = ComApartment;
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(error)?;
        let options = dialog.GetOptions().map_err(error)?;
        dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR).map_err(error)?;
        dialog.SetTitle(title).map_err(error)?;
        dialog.SetOkButtonLabel(w!("选择文件夹")).map_err(error)?;
        match dialog.Show(Some(owner)) {
            Ok(()) => {},
            Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => return Ok(None),
            Err(e) => return Err(error(e)),
        }
        let item = dialog.GetResult().map_err(error)?;
        let path = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(error)?;
        let decoded = PCWSTR(path.0).to_string();
        CoTaskMemFree(Some(path.0.cast()));
        let decoded = decoded.map_err(|_| GfmError::Config("无法读取所选文件夹路径".into()))?;
        Ok(Some(decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_renderer_preferences_and_ui_indices() {
        assert_eq!(RendererPreference::parse("AUTO"), Some(RendererPreference::Auto));
        assert_eq!(RendererPreference::parse(" femtovg "), Some(RendererPreference::FemtoVG));
        assert_eq!(RendererPreference::parse("gl"), Some(RendererPreference::FemtoVG));
        assert_eq!(RendererPreference::parse("software"), Some(RendererPreference::Software));
        assert_eq!(RendererPreference::parse("sw"), Some(RendererPreference::Software));
        assert_eq!(RendererPreference::parse("vulkan"), None);

        for (idx, pref) in [
            (0, RendererPreference::Auto),
            (1, RendererPreference::FemtoVG),
            (2, RendererPreference::Software),
        ] {
            assert_eq!(RendererPreference::from_ui_index(idx), pref);
            assert_eq!(pref.to_ui_index(), idx);
        }
    }

    #[test]
    fn resolves_renderer_precedence_and_auto_fallbacks() {
        let hw = vec!["AMD Radeon RX 7800 XT (primary)".to_string()];
        let sw = vec!["Microsoft Basic Display Driver (primary)".to_string()];

        // CLI / 环境变量优先级最高
        let (p, s, _) = resolve_renderer(
            Some(RendererPreference::Software),
            Some("winit-femtovg"),
            Some(RendererPreference::FemtoVG),
            false,
            &hw,
            false,
        );
        assert_eq!((p, s), (RendererPreference::Software, SelectedRenderer::Software));

        // SLINT_BACKEND 次之
        let (p, s, _) = resolve_renderer(
            None,
            Some("winit-software"),
            Some(RendererPreference::FemtoVG),
            false,
            &hw,
            false,
        );
        assert_eq!((p, s), (RendererPreference::Software, SelectedRenderer::Software));

        // DB 设置再次之
        let (p, s, _) = resolve_renderer(
            None,
            None,
            Some(RendererPreference::FemtoVG),
            true,
            &sw,
            true,
        );
        assert_eq!((p, s), (RendererPreference::FemtoVG, SelectedRenderer::FemtoVG));

        // Auto 模式下依次判定 RDP / 基础显卡 / 上次未完成标记 / 默认硬件
        let (_, s_rdp, _) = resolve_renderer(None, None, None, true, &hw, false);
        assert_eq!(s_rdp, SelectedRenderer::Software);

        let (_, s_basic, _) = resolve_renderer(None, None, None, false, &sw, false);
        assert_eq!(s_basic, SelectedRenderer::Software);

        let (_, s_pending, _) = resolve_renderer(None, None, None, false, &hw, true);
        assert_eq!(s_pending, SelectedRenderer::Software);

        let (p_hw, s_hw, _) = resolve_renderer(None, None, None, false, &hw, false);
        assert_eq!((p_hw, s_hw), (RendererPreference::Auto, SelectedRenderer::FemtoVG));
    }
}
