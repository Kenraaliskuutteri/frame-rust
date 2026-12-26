//! The picture of a wallpaper that is about to be replaced, for the next one to fade out over
//! itself (#181).
//!
//! The manager takes it from the old worker's windows before that worker goes, so that no two
//! video players are open at once (#91), and leaves it in a file for the new worker.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, ReleaseDC,
    SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassNameW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsHungAppWindow,
};
use windows::core::BOOL;

/// `PrintWindow` with what `DirectComposition` and video put on the window, not only GDI.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
const MAGIC: &[u8; 4] = b"FRT1";
/// Larger than any monitor; a longer file is not one of ours.
const MAX_SIDE: u32 = 16_384;

/// Opaque BGRA8 pixels of the wallpaper on one monitor, row after row.
#[derive(Debug)]
pub struct WindowPicture {
    /// Device name of the monitor, such as `\\.\DISPLAY1`.
    pub monitor: String,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl WindowPicture {
    fn file_in(dir: &Path, monitor: &str) -> PathBuf {
        let name: String = monitor
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        dir.join(format!("{name}.frt"))
    }

    /// Writes the picture into `dir`, replacing the one of the same monitor.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be written.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut bytes = Vec::with_capacity(12 + self.bgra.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.width.to_le_bytes());
        bytes.extend_from_slice(&self.height.to_le_bytes());
        bytes.extend_from_slice(&self.bgra);
        std::fs::write(Self::file_in(dir, &self.monitor), bytes)
    }

    /// Reads the picture of `monitor` from `dir` and removes the file: it is used once.
    #[must_use]
    pub fn take(dir: &Path, monitor: &str) -> Option<Self> {
        let file = Self::file_in(dir, monitor);
        let bytes = std::fs::read(&file).ok()?;
        let _ = std::fs::remove_file(&file);
        let header = bytes.get(..12)?;
        let width = u32::from_le_bytes(header.get(4..8)?.try_into().ok()?);
        let height = u32::from_le_bytes(header.get(8..12)?.try_into().ok()?);
        if header.get(..4)? != MAGIC || width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        let bgra = bytes.get(12..)?.to_vec();
        (bgra.len() == width as usize * height as usize * 4).then(|| Self {
            monitor: monitor.to_string(),
            width,
            height,
            bgra,
        })
    }
}

/// The pictures of the wallpaper windows of the worker `pid`, one per monitor it covers.
#[must_use]
pub fn capture_wallpaper_windows(pid: u32) -> Vec<WindowPicture> {
    wallpaper_windows(pid)
        .into_iter()
        .filter_map(|(hwnd, monitor)| capture(hwnd, monitor))
        .collect()
}

struct Search {
    pid: u32,
    found: Vec<(HWND, String)>,
}

fn wallpaper_windows(pid: u32) -> Vec<(HWND, String)> {
    unsafe extern "system" fn child(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the `Search` of the enumeration that is running.
        let search = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut owner = 0u32;
        // SAFETY: Read-only queries on the enumerated window, into local buffers.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        if owner != search.pid || search.found.iter().any(|(h, _)| *h == hwnd) {
            return BOOL(1);
        }
        let mut class = [0u16; 64];
        // SAFETY: As above.
        let len = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
        if !String::from_utf16_lossy(&class[..len]).starts_with("FrameRustWallpaperWindow") {
            return BOOL(1);
        }
        let mut title = [0u16; 96];
        // SAFETY: As above. The title of a window of another process is read without messages.
        let len = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
        // The window is called "frame-rust (<monitor>)".
        if let Some(monitor) = String::from_utf16_lossy(&title[..len])
            .split_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
        {
            search.found.push((hwnd, monitor.to_string()));
        }
        BOOL(1)
    }
    unsafe extern "system" fn top(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: The same `lparam` is passed on; wallpaper windows are children of the desktop.
        unsafe {
            let _ = child(hwnd, lparam);
            let _ = EnumChildWindows(Some(hwnd), Some(child), lparam);
        }
        BOOL(1)
    }
    let mut search = Search {
        pid,
        found: Vec::new(),
    };
    // SAFETY: `search` outlives the synchronous enumeration.
    let _ = unsafe { EnumWindows(Some(top), LPARAM((&raw mut search) as isize)) };
    search.found
}

/// Device contexts and the bitmap of one capture, released together.
struct Canvas {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: Each handle was created for this canvas and is released once.
        unsafe {
            let _ = DeleteDC(self.memory);
            let _ = DeleteObject(self.bitmap.into());
            ReleaseDC(None, self.screen);
        }
    }
}

fn capture(hwnd: HWND, monitor: String) -> Option<WindowPicture> {
    // SAFETY: Read-only queries; a window that does not answer would hold up `PrintWindow`.
    if unsafe { IsHungAppWindow(hwnd) }.as_bool() {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: Valid out pointer.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    let width = u32::try_from(rect.right - rect.left).ok()?;
    let height = u32::try_from(rect.bottom - rect.top).ok()?;
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    // SAFETY: A screen DC, a memory DC and a bitmap that `Canvas` releases.
    let canvas = unsafe {
        let screen = GetDC(None);
        Canvas {
            screen,
            memory: CreateCompatibleDC(Some(screen)),
            bitmap: CreateCompatibleBitmap(screen, width as i32, height as i32),
        }
    };
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative: the first row is the top one.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: The bitmap is selected only while the window is printed into it, and `bgra` holds
    // the `height` rows of 32-bit pixels that `info` describes.
    let rows = unsafe {
        let previous = SelectObject(canvas.memory, canvas.bitmap.into());
        let printed = PrintWindow(hwnd, canvas.memory, PW_RENDERFULLCONTENT).as_bool();
        SelectObject(canvas.memory, previous);
        if !printed {
            return None;
        }
        GetDIBits(
            canvas.memory,
            canvas.bitmap,
            0,
            height,
            Some(bgra.as_mut_ptr().cast::<c_void>()),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    (rows == height as i32).then_some(WindowPicture {
        monitor,
        width,
        height,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_read_back_once() {
        let dir = std::env::temp_dir().join(format!("frame-transition-{}", std::process::id()));
        let picture = WindowPicture {
            monitor: r"\\.\DISPLAY1".into(),
            width: 3,
            height: 2,
            bgra: (0..24).collect(),
        };
        picture.save(&dir).unwrap();
        let back = WindowPicture::take(&dir, r"\\.\DISPLAY1").unwrap();
        assert_eq!((back.width, back.height, back.bgra), (3, 2, picture.bgra));
        assert!(WindowPicture::take(&dir, r"\\.\DISPLAY1").is_none(), "gone");
        std::fs::write(dir.join("DISPLAY2.frt"), b"something else").unwrap();
        assert!(WindowPicture::take(&dir, r"\\.\DISPLAY2").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
