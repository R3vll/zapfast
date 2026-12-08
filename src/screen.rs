//! Screen capture for video calls, on Windows only.
//!
//! A screen is offered as a camera: its frames are copied with GDI into a
//! 32-bit DIB at the size the call asks for, then converted to YUV 4:2:0, which
//! is the layout `camera::Source` hands the encoder. Nothing else in the call
//! path needs to know a screen is behind it.
//!
//! Screen sources are named `screen:monitor:<n>` (one-based, largest first) or
//! `screen:desktop` for the whole desktop.

use std::time::Instant;

/// The size a screen frame is captured at, matching the call's own capture
/// budget. A larger screen is scaled down; a smaller one is left alone.
const LONG_SIDE: usize = 1280;
const SHORT_SIDE: usize = 720;

/// The screen frame rate. Screens change far less often than faces.
pub const SCREEN_FPS: u32 = 15;

/// The prefix every screen device id carries.
pub const PREFIX: &str = "screen:";

/// One rectangle of the desktop to copy, in virtual-screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    x: i32,
    y: i32,
    w: usize,
    h: usize,
}

/// Lists the screens that can be shared, largest first, then the whole desktop.
pub fn sources() -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        let monitors = areas();
        let mut out = Vec::with_capacity(monitors.len() + 1);
        for (index, area) in monitors.into_iter().enumerate() {
            out.push((
                format!("{PREFIX}monitor:{}", index + 1),
                format!("Screen {} ({}x{})", index + 1, area.w, area.h),
            ));
        }
        out.push((format!("{PREFIX}desktop"), "Entire desktop".to_string()));
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Whether this build can share a screen.
pub fn available() -> bool {
    cfg!(windows)
}

/// Whether a call device id names a screen rather than a camera.
pub fn is_screen(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// The desktop rectangles the monitors cover, largest first.
#[cfg(windows)]
fn areas() -> Vec<Area> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, MONITORINFO};

    unsafe extern "system" fn collect(
        monitor: windows_sys::Win32::Graphics::Gdi::HMONITOR,
        _dc: windows_sys::Win32::Graphics::Gdi::HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        unsafe {
            let list = &mut *(data as *mut Vec<Area>);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                let rect = info.rcMonitor;
                let w = (rect.right - rect.left).max(0) as usize;
                let h = (rect.bottom - rect.top).max(0) as usize;
                if w >= 2 && h >= 2 {
                    list.push(Area {
                        x: rect.left,
                        y: rect.top,
                        w,
                        h,
                    });
                }
            }
        }
        1
    }

    let mut found: Vec<Area> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(collect),
            &mut found as *mut Vec<Area> as LPARAM,
        );
    }
    found.sort_by_key(|area| std::cmp::Reverse(area.w * area.h));
    found
}

/// The rectangle the whole desktop spans.
#[cfg(windows)]
fn desktop_area() -> Area {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    unsafe {
        Area {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2) as usize,
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2) as usize,
        }
    }
}

/// The area a device id names.
#[cfg(windows)]
fn area_of(id: &str) -> Result<Area, String> {
    if id == format!("{PREFIX}desktop") {
        return Ok(desktop_area());
    }
    let index: usize = id
        .strip_prefix(&format!("{PREFIX}monitor:"))
        .ok_or_else(|| format!("unknown screen device: {id}"))?
        .parse()
        .map_err(|_| format!("unknown screen device: {id}"))?;
    areas()
        .get(index.saturating_sub(1))
        .copied()
        .ok_or_else(|| format!("screen {index} is not connected"))
}

/// Fits a capture into a budget, both sides even, never scaling up.
fn fit(width: usize, height: usize, (long, short): (usize, usize)) -> (usize, usize) {
    let (wide, tall) = if width >= height {
        (width, height)
    } else {
        (height, width)
    };
    let scale = (long as f64 / wide as f64)
        .min(short as f64 / tall as f64)
        .min(1.0);
    let even = |value: usize| (value.max(2) & !1).max(2);
    let scaled_wide = even((wide as f64 * scale).round() as usize);
    let scaled_tall = even((tall as f64 * scale).round() as usize);
    if width >= height {
        (scaled_wide, scaled_tall)
    } else {
        (scaled_tall, scaled_wide)
    }
}

/// A screen opened for a call, read frame by frame like a camera.
pub struct Source {
    #[cfg(windows)]
    imp: Option<Imp>,
    size: (usize, usize),
    fps: u32,
    /// When the next frame is due. Screens deliver nothing on their own, so the
    /// reader paces them instead of blocking on a driver.
    next: Option<Instant>,
}

impl Source {
    /// Opens a screen. `id` is one of [`sources`].
    pub fn open(id: Option<&str>, budget: (usize, usize), fps: u32) -> Result<Self, String> {
        let id = id.ok_or("no screen chosen")?;
        if !is_screen(id) {
            return Err(format!("not a screen device: {id}"));
        }

        #[cfg(windows)]
        {
            let area = area_of(id)?;
            let size = fit(area.w, area.h, budget);
            let imp = Imp::new(area, size)?;
            log::info!("[CALL] sharing {id} at {}x{}", size.0, size.1);
            Ok(Self {
                imp: Some(imp),
                size,
                fps: fps.clamp(1, SCREEN_FPS),
                next: None,
            })
        }

        #[cfg(not(windows))]
        {
            let _ = (budget, fps);
            Err("sharing a screen is not available on this platform".to_string())
        }
    }

    /// The size frames are delivered at.
    pub fn size(&self) -> (usize, usize) {
        self.size
    }

    /// The frame rate the screen is read at.
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Waits until the next frame is due, so a screen delivers at its rate
    /// without a driver to block on.
    fn pace(&mut self) {
        let period = std::time::Duration::from_micros(1_000_000 / u64::from(self.fps.max(1)));
        let now = Instant::now();
        let due = match self.next {
            Some(due) if due > now => due,
            _ => now,
        };
        if due > now {
            std::thread::sleep(due - now);
        }
        // Never queue up a backlog: after a stall, start pacing afresh.
        self.next = Some(due.max(now) + period);
    }

    /// Copies the screen once into `out` as YUV 4:2:0 of `size`.
    pub fn read(&mut self, out: &mut [u8], size: (usize, usize)) -> crate::camera::Read {
        self.pace();

        #[cfg(windows)]
        {
            let Some(imp) = self.imp.as_mut() else {
                return crate::camera::Read::Ended;
            };
            if size != self.size {
                match imp.resize(size) {
                    Ok(()) => self.size = size,
                    Err(error) => {
                        log::warn!("[CALL] screen could not resize: {error}");
                        return crate::camera::Read::Ended;
                    }
                }
            }
            let captured = Instant::now();
            match imp.grab(out) {
                Ok(()) => crate::camera::Read::Frame(captured),
                Err(error) => {
                    log::warn!("[CALL] screen frame failed: {error}");
                    crate::camera::Read::Ended
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (out, size);
            crate::camera::Read::Ended
        }
    }

    /// Drops one frame, waiting for its slot so the caller keeps the screen's pace.
    pub fn skip(&mut self) -> crate::camera::Read {
        self.pace();
        crate::camera::Read::Frame(Instant::now())
    }

    /// Releases the screen.
    pub fn stop(&mut self) {
        #[cfg(windows)]
        {
            self.imp = None;
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The GDI objects one screen capture holds.
#[cfg(windows)]
struct Imp {
    area: Area,
    screen: windows_sys::Win32::Graphics::Gdi::HDC,
    memory: windows_sys::Win32::Graphics::Gdi::HDC,
    bitmap: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    bits: *mut u8,
    out: (usize, usize),
}

#[cfg(windows)]
impl Imp {
    fn new(area: Area, out: (usize, usize)) -> Result<Self, String> {
        use windows_sys::Win32::Graphics::Gdi::GetDC;

        let screen = unsafe { GetDC(std::ptr::null_mut()) };
        if screen.is_null() {
            return Err("Windows would not hand over the screen".to_string());
        }
        let mut imp = Self {
            area,
            screen,
            memory: std::ptr::null_mut(),
            bitmap: std::ptr::null_mut(),
            bits: std::ptr::null_mut(),
            out: (0, 0),
        };
        imp.resize(out)?;
        Ok(imp)
    }

    /// Rebuilds the offscreen bitmap when the encoder asks for another size.
    fn resize(&mut self, (width, height): (usize, usize)) -> Result<(), String> {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject,
            SetStretchBltMode, BITMAPINFO, BITMAPINFOHEADER, COLORONCOLOR, DIB_RGB_COLORS,
        };

        if self.out == (width, height) && !self.bitmap.is_null() {
            return Ok(());
        }

        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.memory, std::ptr::null_mut());
                DeleteObject(self.bitmap);
                self.bitmap = std::ptr::null_mut();
            }
            if !self.memory.is_null() {
                DeleteDC(self.memory);
                self.memory = std::ptr::null_mut();
            }

            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // A negative height makes the rows run top-down, the order
                // everything else here expects.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..std::mem::zeroed()
            };

            let memory = CreateCompatibleDC(self.screen);
            if memory.is_null() {
                return Err("no memory for the screen picture".to_string());
            }
            self.memory = memory;
            // Stretch mode belongs to the destination of the copy.
            SetStretchBltMode(memory, COLORONCOLOR);

            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(
                memory,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if bitmap.is_null() || bits.is_null() {
                DeleteDC(self.memory);
                self.memory = std::ptr::null_mut();
                return Err("no memory for the screen picture".to_string());
            }
            SelectObject(self.memory, bitmap);
            self.bitmap = bitmap;
            self.bits = bits as *mut u8;
            self.out = (width, height);
        }
        Ok(())
    }

    /// Copies the screen and converts it straight into YUV 4:2:0.
    fn grab(&mut self, out: &mut [u8]) -> Result<(), String> {
        use windows_sys::Win32::Graphics::Gdi::{StretchBlt, CAPTUREBLT, SRCCOPY};

        let (width, height) = self.out;
        let stride = width * 4;
        let needed = width * height + 2 * (width / 2) * (height / 2);
        if width < 2 || height < 2 || out.len() < needed {
            return Err("no room for the screen picture".to_string());
        }

        let copied = unsafe {
            StretchBlt(
                self.memory,
                0,
                0,
                width as i32,
                height as i32,
                self.screen,
                self.area.x,
                self.area.y,
                self.area.w as i32,
                self.area.h as i32,
                SRCCOPY | CAPTUREBLT,
            )
        };
        if copied == 0 {
            return Err("the screen would not be copied".to_string());
        }

        bgra_to_i420(self.bits, stride, width, height, out);
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for Imp {
    fn drop(&mut self) {
        use windows_sys::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, ReleaseDC, SelectObject};
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.memory, std::ptr::null_mut());
                DeleteObject(self.bitmap);
            }
            if !self.memory.is_null() {
                DeleteDC(self.memory);
            }
            if !self.screen.is_null() {
                ReleaseDC(std::ptr::null_mut(), self.screen);
            }
        }
    }
}

/// Converts a top-down BGRA picture to YUV 4:2:0 (BT.601, limited range).
#[cfg(windows)]
fn bgra_to_i420(bits: *const u8, stride: usize, width: usize, height: usize, out: &mut [u8]) {
    let luma_len = width * height;
    let chroma_len = (width / 2) * (height / 2);
    let (luma, rest) = out.split_at_mut(luma_len);
    let (chroma_u, chroma_v) = rest.split_at_mut(chroma_len);

    unsafe {
        for row in 0..height {
            let source = bits.add(row * stride);
            for column in 0..width {
                let pixel = source.add(column * 4);
                let b = *pixel as i32;
                let g = *pixel.add(1) as i32;
                let r = *pixel.add(2) as i32;
                let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
                luma[row * width + column] = y.clamp(0, 255) as u8;
            }
        }

        for row in (0..height).step_by(2) {
            for column in (0..width).step_by(2) {
                let mut sum_b = 0;
                let mut sum_g = 0;
                let mut sum_r = 0;
                for dy in 0..2 {
                    let line = bits.add((row + dy) * stride);
                    for dx in 0..2 {
                        let pixel = line.add((column + dx) * 4);
                        sum_b += *pixel as i32;
                        sum_g += *pixel.add(1) as i32;
                        sum_r += *pixel.add(2) as i32;
                    }
                }
                let (b, g, r) = (sum_b / 4, sum_g / 4, sum_r / 4);
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let index = (row / 2) * (width / 2) + column / 2;
                chroma_u[index] = u.clamp(0, 255) as u8;
                chroma_v[index] = v.clamp(0, 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_ids_are_recognised() {
        assert!(is_screen("screen:monitor:1"));
        assert!(is_screen("screen:desktop"));
        assert!(!is_screen("cam:0"));
        assert!(!is_screen(""));
    }

    #[test]
    fn fitting_keeps_the_shape_and_the_budget() {
        assert_eq!(fit(1920, 1080, (LONG_SIDE, SHORT_SIDE)), (1280, 720));
        assert_eq!(fit(3840, 2160, (LONG_SIDE, SHORT_SIDE)), (1280, 720));
        assert_eq!(fit(1024, 768, (LONG_SIDE, SHORT_SIDE)), (1024, 768));
        assert_eq!(fit(1080, 1920, (LONG_SIDE, SHORT_SIDE)), (720, 1280));
        for (width, height) in [(1281, 721), (801, 601), (3, 3)] {
            let (w, h) = fit(width, height, (LONG_SIDE, SHORT_SIDE));
            assert_eq!(w % 2, 0);
            assert_eq!(h % 2, 0);
            assert!(w <= LONG_SIDE && h <= SHORT_SIDE || w <= SHORT_SIDE && h <= LONG_SIDE);
        }
    }

    #[test]
    fn every_source_is_a_screen() {
        for (id, label) in sources() {
            assert!(is_screen(&id), "{id} is not a screen id");
            assert!(!label.is_empty());
        }
    }
}
