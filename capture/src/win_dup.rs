//! The other Windows capture method: DXGI desktop duplication. It copies the
//! monitor as it is shown, and for a window it cuts the window's rectangle
//! out of it. Unlike Windows Graphics Capture it leaves the mouse pointer of
//! a full-screen game alone (Graphics Capture can make it vanish on the
//! player's own screen), at the price of showing whatever covers the window.
//!
//! Every `unsafe` block is a call into DXGI or Direct3D 11 with pointers to
//! locals that outlive the call.

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::Interface;

use super::{FrameCallback, Trouble};
use crate::cursor::{self, CursorKind, CursorShape};
use crate::{Error, FrameRef, Options, Pacer, Result, Source};

/// How long one wait for a new picture lasts, so that stopping is noticed.
const WAIT_MS: u32 = 100;
/// How often a lost duplication is made again (a game in exclusive full
/// screen or the secure desktop can refuse it for a while).
const REOPEN_EVERY_MS: u64 = 250;

/// The running duplication thread. Dropping it stops the capture.
pub(super) struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The monitor to duplicate, and the window to cut out of it if any.
fn target(source: Source) -> Result<(HMONITOR, Option<HWND>)> {
    match source {
        Source::Monitor(index) => {
            let handles = super::monitor_handles()?;
            let handle = *handles
                .get(index)
                .ok_or_else(|| Error::Os(format!("there is no monitor #{index}")))?;
            Ok((handle, None))
        }
        Source::Window(handle) => {
            let window = HWND(handle as *mut c_void);
            let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
            Ok((monitor, Some(window)))
        }
        Source::Portal => Err(Error::Unsupported),
    }
}

/// The GPU and output that show `monitor`: duplication must run on that GPU.
fn output_for(monitor: HMONITOR) -> Result<(IDXGIAdapter1, IDXGIOutput1, RECT)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut a = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(a) } {
        a += 1;
        let mut o = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(o) } {
            o += 1;
            let desc = unsafe { output.GetDesc()? };
            if desc.Monitor == monitor {
                return Ok((adapter, output.cast()?, desc.DesktopCoordinates));
            }
        }
    }
    Err(Error::Os("no GPU output shows this monitor".to_owned()))
}

fn create_device(
    adapter: &IDXGIAdapter1,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let failed = || windows::core::Error::from(windows::Win32::Foundation::E_FAIL);
    Ok((device.ok_or_else(failed)?, context.ok_or_else(failed)?))
}

/// The part of the output to send, in the output's own pixels: all of it, or
/// the window's visible frame clipped to it. `None` when there is nothing to
/// show (the window is minimized or off this monitor).
fn crop(window: Option<HWND>, output: RECT) -> Option<RECT> {
    let (ow, oh) = (output.right - output.left, output.bottom - output.top);
    let Some(window) = window else {
        return Some(RECT {
            left: 0,
            top: 0,
            right: ow,
            bottom: oh,
        });
    };
    if unsafe { IsIconic(window) }.as_bool() {
        return None;
    }
    let mut frame = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
    }
    .ok()?;
    let rect = RECT {
        left: (frame.left - output.left).clamp(0, ow),
        top: (frame.top - output.top).clamp(0, oh),
        right: (frame.right - output.left).clamp(0, ow),
        bottom: (frame.bottom - output.top).clamp(0, oh),
    };
    (rect.right - rect.left >= 2 && rect.bottom - rect.top >= 2).then_some(rect)
}

/// Starts duplicating `source` on its own thread. Returns once the first
/// attempt to duplicate worked or failed, with the size of the first picture.
pub(super) fn start(
    source: Source,
    options: Options,
    on_frame: FrameCallback,
    trouble: Arc<Mutex<Trouble>>,
    paced_out: Arc<AtomicU64>,
) -> Result<(Worker, (u32, u32))> {
    let (monitor, window) = target(source)?;
    // Handles are plain numbers to Windows, but not `Send` in Rust.
    let window = window.map(|w| w.0 as isize);
    let monitor = monitor.0 as isize;
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(u32, u32)>>();
    let thread = {
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("telinhas-duplication".to_owned())
            .spawn(move || {
                let window = window.map(|w| HWND(w as *mut c_void));
                let monitor = HMONITOR(monitor as *mut c_void);
                let mut duplication = match Duplication::open(monitor, window) {
                    Ok(duplication) => {
                        let _ = ready_tx.send(Ok(duplication.size()));
                        duplication
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                duplication.run(options, on_frame, &stop, &trouble, &paced_out);
            })
            .map_err(|e| Error::Os(e.to_string()))?
    };
    let size = ready_rx
        .recv()
        .map_err(|_| Error::Os("the duplication thread ended".to_owned()))??;
    Ok((
        Worker {
            stop,
            thread: Some(thread),
        },
        size,
    ))
}

struct Duplication {
    /// Kept so that the output stays valid as long as the duplication.
    _adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// `None` after it was lost, until it can be made again.
    duplication: Option<IDXGIOutputDuplication>,
    /// The last time making it again was tried.
    retried_at: Option<Instant>,
    /// Where the output sits on the desktop.
    bounds: RECT,
    window: Option<HWND>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pointer: Option<CursorShape>,
    pointer_at: (i32, i32),
    pointer_visible: bool,
    /// The last picture of the screen itself, tightly packed, with its
    /// width and height: when only the pointer moved, the pointer is drawn on
    /// this again. The screen Windows hands with such an update was not
    /// renewed, and with a game in full screen it can be an old or black one,
    /// which made the broadcast flicker as the mouse moved.
    screen: (Vec<u8>, u32, u32),
    /// The picture with the pointer drawn in, when it is drawn.
    with_pointer: Vec<u8>,
    pacer: Option<Pacer>,
    started: Instant,
}

impl Duplication {
    fn open(monitor: HMONITOR, window: Option<HWND>) -> Result<Self> {
        let (adapter, output, bounds) = output_for(monitor)?;
        let (device, context) = create_device(&adapter)?;
        let duplication = unsafe { output.DuplicateOutput(&device)? };
        Ok(Self {
            _adapter: adapter,
            output,
            device,
            context,
            duplication: Some(duplication),
            retried_at: None,
            bounds,
            window,
            staging: None,
            pointer: None,
            pointer_at: (0, 0),
            pointer_visible: false,
            screen: (Vec::new(), 0, 0),
            with_pointer: Vec::new(),
            pacer: None,
            started: Instant::now(),
        })
    }

    fn size(&self) -> (u32, u32) {
        match crop(self.window, self.bounds) {
            Some(r) => ((r.right - r.left) as u32, (r.bottom - r.top) as u32),
            None => (
                (self.bounds.right - self.bounds.left) as u32,
                (self.bounds.bottom - self.bounds.top) as u32,
            ),
        }
    }

    /// Duplication is lost when the display mode changes, a game takes the
    /// screen in exclusive full screen, or the secure desktop shows. The lost
    /// one must be released before another is made (Windows refuses a second
    /// one meanwhile, "access denied"), and asking a lost one for pictures only
    /// answers "invalid call". So: drop it, then try again now and then.
    fn lose(&mut self) {
        self.duplication = None;
        self.retried_at = None;
    }

    /// Makes the duplication again if it is gone and it is time to try.
    fn reopen(&mut self) -> windows::core::Result<()> {
        if self.duplication.is_some()
            || self
                .retried_at
                .is_some_and(|at| at.elapsed() < Duration::from_millis(REOPEN_EVERY_MS))
        {
            return Ok(());
        }
        self.retried_at = Some(Instant::now());
        if let Ok(desc) = unsafe { self.output.GetDesc() } {
            self.bounds = desc.DesktopCoordinates;
        }
        self.duplication = Some(unsafe { self.output.DuplicateOutput(&self.device)? });
        self.staging = None;
        self.screen = (Vec::new(), 0, 0);
        Ok(())
    }

    fn device_lost(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    fn run(
        &mut self,
        options: Options,
        mut on_frame: FrameCallback,
        stop: &AtomicBool,
        trouble: &Mutex<Trouble>,
        paced_out: &AtomicU64,
    ) {
        self.started = Instant::now();
        self.pacer = options.max_fps.filter(|fps| *fps > 0).map(Pacer::new);
        let note = |error: &windows::core::Error, lost: bool| {
            let mut trouble = trouble.lock().unwrap_or_else(PoisonError::into_inner);
            trouble.errors += 1;
            trouble.last_error = Some(error.to_string());
            trouble.device_lost |= lost;
        };
        while !stop.load(Ordering::Relaxed) {
            if let Err(error) = self.reopen() {
                let lost = self.device_lost();
                note(&error, lost);
                if lost {
                    return;
                }
            }
            let Some(duplication) = self.duplication.clone() else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match unsafe { duplication.AcquireNextFrame(WAIT_MS, &mut info, &mut resource) } {
                Ok(()) => {}
                Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(error) => {
                    // Lost (or broken in any other way): start over with a new one.
                    if error.code() != DXGI_ERROR_ACCESS_LOST {
                        note(&error, self.device_lost());
                    }
                    if self.device_lost() {
                        return;
                    }
                    self.lose();
                    continue;
                }
            }
            let delivered = self.deliver(&info, resource, &options, paced_out, &mut on_frame);
            let _ = unsafe { duplication.ReleaseFrame() };
            if let Err(error) = delivered {
                if error.code() != DXGI_ERROR_ACCESS_LOST {
                    note(&error, self.device_lost());
                }
                self.lose();
            }
        }
    }

    /// Reads one acquired picture and hands it on.
    fn deliver(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
        options: &Options,
        paced_out: &AtomicU64,
        on_frame: &mut FrameCallback,
    ) -> windows::core::Result<()> {
        let pointer_moved = info.LastMouseUpdateTime != 0;
        if pointer_moved {
            self.pointer_visible = info.PointerPosition.Visible.as_bool();
            let p = info.PointerPosition.Position;
            self.pointer_at = (p.x, p.y);
        }
        if info.PointerShapeBufferSize > 0 {
            self.read_pointer_shape(info.PointerShapeBufferSize)?;
        }
        // Only the pointer moved: nothing new unless the pointer is drawn.
        if info.LastPresentTime == 0 && !(options.cursor && pointer_moved) {
            return Ok(());
        }
        let micros = self.started.elapsed().as_micros() as i64;
        if let Some(pacer) = &mut self.pacer
            && !pacer.accept(micros)
        {
            paced_out.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let Some(area) = crop(self.window, self.bounds) else {
            return Ok(());
        };
        let (w, h) = (
            (area.right - area.left) as u32,
            (area.bottom - area.top) as u32,
        );
        let copy_started = Instant::now();
        let renewed = info.LastPresentTime != 0;
        if renewed || (self.screen.1, self.screen.2) != (w, h) {
            // Only a renewed screen is read (or one of a new size, which
            // has nothing older to stand for it).
            let Some(resource) = resource else {
                return Ok(());
            };
            let texture: ID3D11Texture2D = resource.cast()?;
            let staging = self.staging(w, h)?;
            let region = D3D11_BOX {
                left: area.left as u32,
                top: area.top as u32,
                front: 0,
                right: area.right as u32,
                bottom: area.bottom as u32,
                back: 1,
            };
            unsafe {
                self.context.CopySubresourceRegion(
                    &staging,
                    0,
                    0,
                    0,
                    0,
                    &texture,
                    0,
                    Some(&region),
                );
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            }
            let stride = mapped.RowPitch as usize;
            let bytes = unsafe {
                std::slice::from_raw_parts(mapped.pData as *const u8, stride * h as usize)
            };
            let row = w as usize * 4;
            let screen = &mut self.screen.0;
            screen.clear();
            for line in bytes.chunks(stride).take(h as usize) {
                screen.extend_from_slice(&line[..row]);
            }
            unsafe { self.context.Unmap(&staging, 0) };
            (self.screen.1, self.screen.2) = (w, h);
        }
        let row = w as usize * 4;
        let draw_pointer = options.cursor && self.pointer_visible && self.pointer.is_some();
        let bgra: &[u8] = if draw_pointer {
            self.with_pointer.clear();
            self.with_pointer.extend_from_slice(&self.screen.0);
            if let Some(shape) = &self.pointer {
                cursor::draw(
                    &mut self.with_pointer,
                    w,
                    h,
                    shape,
                    self.pointer_at.0 - area.left,
                    self.pointer_at.1 - area.top,
                );
            }
            &self.with_pointer
        } else {
            &self.screen.0
        };
        let copy_micros = copy_started.elapsed().as_micros() as u32;
        on_frame(FrameRef {
            width: w,
            height: h,
            stride: row,
            bgra,
            system_micros: micros,
            copy_micros,
        });
        Ok(())
    }

    fn staging(&mut self, width: u32, height: u32) -> windows::core::Result<ID3D11Texture2D> {
        if let Some((texture, w, h)) = &self.staging
            && *w == width
            && *h == height
        {
            return Ok(texture.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut created = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut created))?
        };
        let created = created
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        self.staging = Some((created.clone(), width, height));
        Ok(created)
    }

    fn read_pointer_shape(&mut self, size: u32) -> windows::core::Result<()> {
        let Some(duplication) = &self.duplication else {
            return Ok(());
        };
        let mut data = vec![0u8; size as usize];
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        unsafe {
            duplication.GetFramePointerShape(
                size,
                data.as_mut_ptr() as *mut c_void,
                &mut required,
                &mut info,
            )?;
        }
        let kind = match info.Type as i32 {
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 => CursorKind::Monochrome,
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 => CursorKind::Color,
            t if t == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 => CursorKind::MaskedColor,
            _ => return Ok(()),
        };
        self.pointer = Some(CursorShape {
            kind,
            width: info.Width,
            // A monochrome shape holds two masks, one above the other.
            height: if kind == CursorKind::Monochrome {
                info.Height / 2
            } else {
                info.Height
            },
            pitch: info.Pitch,
            data,
        });
        Ok(())
    }
}
