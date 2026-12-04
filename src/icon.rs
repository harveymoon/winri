//! Extract a window's app icon as RGBA pixels suitable for an iced
//! `image::Handle`. Used by the overview view to render small app icons
//! next to thumbnail labels.

use std::ffi::c_void;

use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC,
        GetDIBits, GetObjectW, HGDIOBJ, ReleaseDC,
    },
    UI::WindowsAndMessaging::{
        DestroyIcon, GCLP_HICON, GCLP_HICONSM, GET_CLASS_LONG_INDEX, GetClassLongPtrW,
        GetIconInfo, HICON, ICONINFO, IMAGE_ICON, LR_LOADFROMFILE, LoadImageW,
        SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    },
};

const WM_GETICON: u32 = 0x007F;
const ICON_SMALL: usize = 0;
const ICON_BIG: usize = 1;
const ICON_SMALL2: usize = 2;
/// How long to wait for a window's WM_GETICON response before giving up.
/// `SMTO_ABORTIFHUNG` means a hung target returns immediately; this is the
/// upper bound for a *non-hung but slow* response.
const ICON_RESPONSE_TIMEOUT_MS: u32 = 80;

/// Try the standard sources of a window's icon, in quality-descending
/// order. Returns the first non-null HICON, or None if none of them are
/// available (e.g. UWP host windows, system console).
///
/// Uses `SendMessageTimeoutW` with `SMTO_ABORTIFHUNG` so a frozen target
/// app can't block winri's event loop. `GetClassLongPtrW` is a non-
/// message query (kernel state lookup), so it doesn't need the timeout
/// dance.
fn fetch_hicon(hwnd_raw: u64) -> Option<HICON> {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        // Big first: the overview draws icons at 48 px, and the small
        // (16 px) variants look blurry scaled up that far.
        for icon_type in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut result: usize = 0;
            let lresult = SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(icon_type),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                ICON_RESPONSE_TIMEOUT_MS,
                Some(&raw mut result),
            );
            if lresult.0 != 0 && result != 0 {
                return Some(HICON(result as *mut c_void));
            }
        }
        for nindex in [GCLP_HICON, GCLP_HICONSM] {
            let v = GetClassLongPtrW(hwnd, GET_CLASS_LONG_INDEX(nindex.0));
            if v != 0 {
                return Some(HICON(v as *mut c_void));
            }
        }
    }
    None
}

/// Extract an HICON's pixels and return them as `(width, height, RGBA
/// top-down)`. Returns `None` if the icon's bitmap can't be introspected.
fn hicon_to_rgba(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(hicon, &raw mut info) }.ok()?;

    let mut bmp = BITMAP::default();
    #[allow(clippy::cast_possible_truncation)]
    let bmp_size = std::mem::size_of::<BITMAP>() as i32;
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(info.hbmColor.0),
            bmp_size,
            Some(&raw mut bmp as *mut c_void),
        )
    };
    let cleanup = |info: &ICONINFO| {
        if !info.hbmColor.0.is_null() {
            let _ = unsafe { DeleteObject(HGDIOBJ(info.hbmColor.0)) };
        }
        if !info.hbmMask.0.is_null() {
            let _ = unsafe { DeleteObject(HGDIOBJ(info.hbmMask.0)) };
        }
    };
    if got == 0 {
        cleanup(&info);
        return None;
    }

    #[allow(clippy::cast_sign_loss)]
    let width = bmp.bmWidth.max(0) as u32;
    #[allow(clippy::cast_sign_loss)]
    let height = bmp.bmHeight.max(0) as u32;
    if width == 0 || height == 0 {
        cleanup(&info);
        return None;
    }

    let pixel_count = (width as usize) * (height as usize);
    let mut bgra = vec![0u8; pixel_count * 4];

    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            #[allow(clippy::cast_possible_wrap)]
            biWidth: width as i32,
            // Negative height = top-down rows.
            #[allow(clippy::cast_possible_wrap)]
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let screen_dc = unsafe { GetDC(None) };
    let copied = unsafe {
        GetDIBits(
            screen_dc,
            info.hbmColor,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &raw mut bi,
            DIB_RGB_COLORS,
        )
    };
    let _ = unsafe { ReleaseDC(None, screen_dc) };
    cleanup(&info);

    if copied == 0 {
        return None;
    }

    // BGRA → RGBA.
    for chunk in bgra.chunks_exact_mut(4) {
        chunk.swap(0, 2);
    }

    // Older icons (16/24-bit) have no alpha channel — every byte is 0.
    // Detect that and assume fully opaque.
    let any_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
    if !any_alpha {
        for chunk in bgra.chunks_exact_mut(4) {
            chunk[3] = 255;
        }
    }

    Some((width, height, bgra))
}

/// Convenience entry: fetch an icon for `hwnd_raw` and return its RGBA
/// representation, or `None` if it doesn't expose one.
pub fn fetch_icon_rgba(hwnd_raw: u64) -> Option<(u32, u32, Vec<u8>)> {
    let hicon = fetch_hicon(hwnd_raw)?;
    hicon_to_rgba(hicon)
}

/// Load an icon from a file path (typically a `.ico`) and convert to
/// RGBA. Used by `config.app_overrides[*].icon_path` so Electron apps
/// can display their bundled icon in the overview instead of the
/// generic frame icon they advertise to `WM_GETICON`. Returns `None`
/// on any failure (file missing, unreadable format, etc.) so callers
/// can transparently fall back to the HWND-derived icon.
pub fn load_icon_rgba_from_path(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let pcwstr = windows_strings::PCWSTR::from_raw(wide.as_ptr());
    let handle = unsafe {
        LoadImageW(
            None,
            pcwstr,
            IMAGE_ICON,
            // Pick the 64 px frame from the .ico (or the closest one) so
            // the 48 px overview icon is downscaled, not upscaled.
            64,
            64,
            LR_LOADFROMFILE,
        )
    }
    .ok()?;
    if handle.0.is_null() {
        return None;
    }
    let hicon = HICON(handle.0);
    let rgba = hicon_to_rgba(hicon);
    // Not LR_SHARED, so the icon is ours to free.
    let _ = unsafe { DestroyIcon(hicon) };
    rgba
}
