//! Screen recorder (`--record`), Snipping Tool's Record: the main screen to an H.264 MP4 in
//! Videos\Screen Recordings, at 15 frames a second, with Media Foundation's own encoder.
//! A small Stop button stays on top while recording and keeps itself out of the video.
//! ponytail: whole main screen only (no area picking), no sound, no pointer drawn in.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static STOP: AtomicBool = AtomicBool::new(false);
const FPS: u32 = 15;

/// "Screen Recording 2026-11-19 021530.mp4", like Snipping Tool's own names.
pub fn file_name(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16) -> String {
    format!("Screen Recording {y:04}-{mo:02}-{d:02} {h:02}{mi:02}{s:02}.mp4")
}

/// H.264 wants even sizes.
pub fn even(v: i32) -> u32 {
    (v.max(2) & !1) as u32
}

unsafe fn record(path: &str, w: u32, h: u32) -> windows::core::Result<()> {
    MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    let writer = MFCreateSinkWriterFromURL(&windows::core::HSTRING::from(path), None, None)?;
    let out = MFCreateMediaType()?;
    out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    out.SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)?;
    out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    out.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
    out.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
    out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    let stream = writer.AddStream(&out)?;
    let inp = MFCreateMediaType()?;
    inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
    inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    inp.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
    inp.SetUINT64(&MF_MT_FRAME_RATE, ((FPS as u64) << 32) | 1)?;
    inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4)?; // rows top to bottom
    writer.SetInputMediaType(stream, &inp, None)?;
    writer.BeginWriting()?;

    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let bmp = CreateCompatibleBitmap(screen, w as i32, h as i32);
    let old = SelectObject(mem, bmp.into());
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let bytes = (w * h * 4) as usize;
    let frame_100ns = 10_000_000 / FPS as i64;
    let start = std::time::Instant::now();
    let mut n: i64 = 0;
    while !STOP.load(Relaxed) {
        let _ = BitBlt(mem, 0, 0, w as i32, h as i32, Some(screen), 0, 0, SRCCOPY | CAPTUREBLT);
        let buf = MFCreateMemoryBuffer(bytes as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        GetDIBits(mem, bmp, 0, h, Some(p as *mut _), &bi as *const _ as *mut _, DIB_RGB_COLORS);
        buf.Unlock()?;
        buf.SetCurrentLength(bytes as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(n * frame_100ns)?;
        sample.SetSampleDuration(frame_100ns)?;
        writer.WriteSample(stream, &sample)?;
        n += 1;
        // keep to the clock: a slow frame is followed at once, never doubled up
        let next = std::time::Duration::from_nanos((n * frame_100ns * 100) as u64);
        if let Some(wait) = next.checked_sub(start.elapsed()) {
            std::thread::sleep(wait);
        }
    }
    SelectObject(mem, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
    writer.Finalize()?;
    Ok(())
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP => { STOP.store(true, Relaxed); let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let bg = CreateSolidBrush(COLORREF(0x2B2B2B));
            FillRect(dc, &rc, bg);
            let _ = DeleteObject(bg.into());
            let red = CreateSolidBrush(COLORREF(0x2B2BE8)); // BGR
            let o = SelectObject(dc, red.into());
            let _ = Ellipse(dc, 12, rc.bottom / 2 - 7, 26, rc.bottom / 2 + 7);
            SelectObject(dc, o);
            let _ = DeleteObject(red.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0xFFFFFF));
            let mut t: Vec<u16> = "Recording \u{2014} click to stop".encode_utf16().collect();
            let mut r = RECT { left: 34, ..rc };
            DrawTextW(dc, &mut t, &mut r, DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => { STOP.store(true, Relaxed); PostQuitMessage(0); LRESULT(0) }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub fn run() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let (w, h) = (even(GetSystemMetrics(SM_CXSCREEN)), even(GetSystemMetrics(SM_CYSCREEN)));
        let dir = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Videos").join("Screen Recordings");
        let _ = std::fs::create_dir_all(&dir);
        let t = windows::Win32::System::SystemInformation::GetLocalTime();
        let path = dir.join(file_name(t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)).to_string_lossy().into_owned();

        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: w!("shellbits_recorder"), hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(bar) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("shellbits_recorder"), w!("Recording"), WS_POPUP | WS_VISIBLE, (w as i32 - 260) / 2, 12, 260, 40, None, None, Some(inst.into()), None) else { return };
        let round = 2u32;
        let _ = DwmSetWindowAttribute(bar, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, 4);
        let _ = SetWindowDisplayAffinity(bar, WDA_EXCLUDEFROMCAPTURE); // the Stop button is not in the video

        let p2 = path.clone();
        let worker = std::thread::spawn(move || {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            let r = record(&p2, w, h);
            if let Err(e) = &r {
                let _ = std::fs::write(std::env::temp_dir().join("shellbits-record-error.txt"), format!("{e:?}"));
            }
            r.is_ok()
        });
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        STOP.store(true, Relaxed);
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_and_sizes() {
        assert_eq!(super::file_name(2026, 11, 19, 2, 15, 30), "Screen Recording 2026-11-19 021530.mp4");
        assert_eq!(super::even(1081), 1080);
        assert_eq!(super::even(0), 2);
    }
}
