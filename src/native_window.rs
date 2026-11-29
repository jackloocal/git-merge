//! Win32 integration for the Slint host window. Keep the OS frame and own the folder dialog.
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

pub(crate) fn select_backend() -> std::result::Result<(), slint::PlatformError> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_window_attributes_hook(|attrs| {
            if high_contrast() { attrs } else { attrs.with_theme(Some(Theme::Dark)) }
        })
        .select()
}

fn hwnd(window: &impl HasWindowHandle) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

pub(crate) async fn apply_caption_colors(window: &slint::Window) {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DwmSetWindowAttribute,
    };

    let Ok(native) = window.winit_window().await else { return };
    if high_contrast() { return }
    let Some(hwnd) = hwnd(native.as_ref()) else { return };
    // COLORREF is 0x00BBGGRR. Track Theme.bg-layer and Theme.t1 in ui/app.slint.
    let bg = 0x0025_201D_u32;
    let fg = 0x00F1_ECE9_u32;
    let size = std::mem::size_of::<u32>() as u32;
    unsafe {
        // Windows 11 supports explicit caption colors. If unsupported, keep the winit theme.
        if DwmSetWindowAttribute(hwnd.0, DWMWA_CAPTION_COLOR as u32, (&bg as *const u32).cast(), size) >= 0 {
            let _ = DwmSetWindowAttribute(hwnd.0, DWMWA_TEXT_COLOR as u32, (&fg as *const u32).cast(), size);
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
