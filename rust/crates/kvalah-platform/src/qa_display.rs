//! Read only a QA marker in a window owned by the current process.
use std::{
    io,
    ptr::NonNull,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HMODULE, HWND, POINT, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11DeviceContext, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC,
                },
                CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_ERROR_WAS_STILL_DRAWING, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC,
                IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
            },
            Gdi::{ClientToScreen, MONITOR_DEFAULTTONULL, MonitorFromWindow},
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
                GetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetClientRect, GetWindowThreadProcessId, IsIconic,
                IsWindowVisible, WindowFromPoint,
            },
        },
    },
    core::Interface,
};

const CELLS: usize = 8;

/// Read the Windows performance counter and its tick frequency.
pub fn qpc() -> io::Result<(u64, u64)> {
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    let (mut tick, mut frequency) = (0i64, 0i64);
    // Both calls fill initialized integers and have no system side effects.
    if unsafe {
        QueryPerformanceCounter(&mut tick) == 0 || QueryPerformanceFrequency(&mut frequency) == 0
    } {
        return Err(io::Error::last_os_error());
    }
    if tick <= 0 || frequency <= 0 {
        return Err(invalid("Windows QPC is unavailable"));
    }
    Ok((tick as u64, frequency as u64))
}

pub struct QaMarkerRegion {
    pub left: i32,
    pub top: i32,
    pub side: i32,
}

pub struct DisplayedQaMarker {
    pub pattern: u64,
    pub presented_qpc: u64,
}

pub struct QaDisplay {
    window: HWND,
    region: QaMarkerRegion,
    output: DXGI_OUTPUT_DESC,
    duplication: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    last_presented: u64,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn window_bounds(window: HWND, region: &QaMarkerRegion) -> io::Result<RECT> {
    let mut pid = 0;
    let mut client = RECT::default();
    // Queries only the live window and session. The sample never reads
    // outside the supplied marker in the visible, current-process window.
    unsafe {
        if GetWindowThreadProcessId(window, Some(&mut pid)) == 0
            || pid != std::process::id()
            || GetAncestor(window, GA_ROOT) != window
            || !IsWindowVisible(window).as_bool()
            || IsIconic(window).as_bool()
            || GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext())
                != DPI_AWARENESS_PER_MONITOR_AWARE
        {
            return Err(invalid(
                "QA marker window is unavailable or belongs to another process",
            ));
        }
        GetClientRect(window, &mut client).map_err(io::Error::other)?;
    }
    let right = region
        .left
        .checked_add(region.side)
        .ok_or_else(|| invalid("invalid QA marker geometry"))?;
    let bottom = region
        .top
        .checked_add(region.side)
        .ok_or_else(|| invalid("invalid QA marker geometry"))?;
    if !(16..=64).contains(&region.side)
        || region.left < client.left
        || region.top < client.top
        || right > client.right
        || bottom > client.bottom
    {
        return Err(invalid("QA marker does not fit the window client area"));
    }
    let mut origin = POINT {
        x: region.left,
        y: region.top,
    };
    // This also refuses a covered window instead of recognizing a frame on
    // a different window at the same desktop coordinates.
    unsafe {
        if !ClientToScreen(window, &mut origin).as_bool() {
            return Err(invalid("QA marker has no visible desktop coordinates"));
        }
        let right = origin
            .x
            .checked_add(region.side)
            .ok_or_else(|| invalid("invalid desktop marker geometry"))?;
        let bottom = origin
            .y
            .checked_add(region.side)
            .ok_or_else(|| invalid("invalid desktop marker geometry"))?;
        for x in [origin.x, right - 1] {
            for y in [origin.y, bottom - 1] {
                if GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) != window {
                    return Err(invalid("QA marker is covered or has moved"));
                }
            }
        }
        Ok(RECT {
            left: origin.x,
            top: origin.y,
            right,
            bottom,
        })
    }
}

fn output_for(window: HWND) -> io::Result<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> {
    // DXGI requires a device created from the same adapter as the monitor.
    // Enumeration neither creates a window nor changes display settings.
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
        if monitor.0.is_null() {
            return Err(invalid("QA window is not on an active display"));
        }
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(io::Error::other)?;
        for id in 0.. {
            let adapter = match factory.EnumAdapters1(id) {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(io::Error::other(error)),
            };
            for index in 0.. {
                let output = match adapter.EnumOutputs(index) {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(io::Error::other(error)),
                };
                let desc = output.GetDesc().map_err(io::Error::other)?;
                if desc.Monitor == monitor
                    && desc.AttachedToDesktop.as_bool()
                    && desc.Rotation == DXGI_MODE_ROTATION_IDENTITY
                {
                    return Ok((adapter, output.cast().map_err(io::Error::other)?, desc));
                }
            }
        }
    }
    Err(invalid("QA marker requires an attached, unrotated output"))
}

fn relative_box(rect: &RECT, output: &RECT) -> Option<D3D11_BOX> {
    if rect.left < output.left
        || rect.top < output.top
        || rect.right > output.right
        || rect.bottom > output.bottom
    {
        return None;
    }
    Some(D3D11_BOX {
        left: u32::try_from(rect.left.checked_sub(output.left)?).ok()?,
        top: u32::try_from(rect.top.checked_sub(output.top)?).ok()?,
        front: 0,
        right: u32::try_from(rect.right.checked_sub(output.left)?).ok()?,
        bottom: u32::try_from(rect.bottom.checked_sub(output.top)?).ok()?,
        back: 1,
    })
}

fn matches_pattern(pixels: &[u8], stride: usize, side: usize, pattern: u64) -> bool {
    for row in 0..CELLS {
        for column in 0..CELLS {
            let y = (2 * row + 1) * side / (2 * CELLS);
            let x = (2 * column + 1) * side / (2 * CELLS);
            let offset = y * stride + x * 4;
            let Some(pixel) = pixels.get(offset..offset + 3) else {
                return false;
            };
            let white = pattern & (1 << (row * CELLS + column)) != 0;
            if !pixel
                .iter()
                .all(|&level| if white { level >= 232 } else { level <= 24 })
            {
                return false;
            }
        }
    }
    true
}

impl QaDisplay {
    pub fn open(own_window: usize, region: QaMarkerRegion) -> io::Result<Self> {
        let window = HWND(own_window as *mut _);
        let rect = window_bounds(window, &region)?;
        let (adapter, output, desc) = output_for(window)?;
        relative_box(&rect, &desc.DesktopCoordinates)
            .ok_or_else(|| invalid("QA marker spans multiple outputs"))?;
        let mut device = None;
        let mut context = None;
        let mut staging = None;
        let duplication = unsafe {
            // All COM interfaces remain local to the observing thread. The
            // CPU-readable surface is exactly the size of the QA marker.
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                Default::default(),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(io::Error::other)?;
            let device = device.ok_or_else(|| invalid("missing QA display device"))?;
            device
                .CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: region.side as u32,
                        Height: region.side as u32,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut staging),
                )
                .map_err(io::Error::other)?;
            output.DuplicateOutput(&device).map_err(io::Error::other)?
        };
        Ok(Self {
            window,
            region,
            output: desc,
            duplication,
            context: context.ok_or_else(|| invalid("missing QA display context"))?,
            staging: staging.ok_or_else(|| invalid("missing QA marker texture"))?,
            last_presented: 0,
        })
    }

    pub fn poll(
        &mut self,
        pattern: u64,
        not_before_qpc: u64,
    ) -> io::Result<Option<DisplayedQaMarker>> {
        if pattern == 0 || pattern == u64::MAX || not_before_qpc == 0 {
            return Err(invalid("invalid event-specific QA marker or QPC boundary"));
        }
        let position = window_bounds(self.window, &self.region)?;
        let region = relative_box(&position, &self.output.DesktopCoordinates)
            .ok_or_else(|| invalid("QA marker moved off the observed output"))?;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut texture: Option<IDXGIResource> = None;
        // A zero timeout never waits to capture the next desktop frame.
        match unsafe {
            self.duplication
                .AcquireNextFrame(0, &mut info, &mut texture)
        } {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(error) => return Err(io::Error::other(error)),
        }
        let result = (|| {
            let present = u64::try_from(info.LastPresentTime).map_err(io::Error::other)?;
            if present < not_before_qpc
                || present <= self.last_presented
                || info.AccumulatedFrames != 1
                || info.ProtectedContentMaskedOut.as_bool()
            {
                return Ok(None);
            }
            let resource = texture.ok_or_else(|| invalid("QA display frame has no surface"))?;
            let desktop: ID3D11Texture2D = resource.cast().map_err(io::Error::other)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // The source is never CPU mapped. Only the bounded marker region
            // is copied, and callers receive the observed pattern and clock.
            unsafe {
                desktop.GetDesc(&mut desc);
                if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                    || region.right > desc.Width
                    || region.bottom > desc.Height
                {
                    return Err(invalid("desktop image differs from the QA marker surface"));
                }
                self.context.CopySubresourceRegion(
                    &self.staging,
                    0,
                    0,
                    0,
                    0,
                    &desktop,
                    0,
                    Some(&region),
                );
            }
            let matched = self.read_marker(pattern)?;
            let end = window_bounds(self.window, &self.region)?;
            if !matched || [position.left, position.top] != [end.left, end.top] {
                return Ok(None);
            }
            Ok(Some(DisplayedQaMarker {
                pattern,
                presented_qpc: present,
            }))
        })();
        // The exact acquisition is released even when the marker or timer is invalid.
        let released = unsafe { self.duplication.ReleaseFrame() }.map_err(io::Error::other);
        let sample = result?;
        released?;
        if let Some(frame) = &sample {
            self.last_presented = frame.presented_qpc;
        }
        Ok(sample)
    }

    fn read_marker(&self, pattern: u64) -> io::Result<bool> {
        let start = Instant::now();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        loop {
            // DO_NOT_WAIT gives the driver a bounded opportunity to complete the small copy.
            match unsafe {
                self.context.Map(
                    &self.staging,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                )
            } {
                Ok(()) => break,
                Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    if start.elapsed() >= Duration::from_millis(8) {
                        return Ok(false);
                    }
                    std::thread::yield_now();
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let side = self.region.side as usize;
        let stride = mapped.RowPitch as usize;
        let matches = stride >= side * 4
            && NonNull::new(mapped.pData.cast::<u8>())
                .and_then(|address| {
                    let bytes = stride.checked_mul(side - 1)?.checked_add(side * 4)?;
                    // D3D11 owns the mapped staging texture until Unmap. This
                    // covers its visible rows and excludes padding after the last row.
                    Some(matches_pattern(
                        unsafe { std::slice::from_raw_parts(address.as_ptr(), bytes) },
                        stride,
                        side,
                        pattern,
                    ))
                })
                .unwrap_or(false);
        // The staging pointer is never retained past this call.
        unsafe { self.context.Unmap(&self.staging, 0) };
        Ok(matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_only_the_fixed_grid_and_rejects_a_changed_cell() {
        let mut pixels = [0; 16 * 16 * 4];
        let pattern = 0x80;
        let offset = (16 + 15) * 4;
        pixels[offset..offset + 3].fill(255);
        assert!(matches_pattern(&pixels, 16 * 4, 16, pattern));
        assert!(!matches_pattern(&pixels, 16 * 4, 16, pattern + 1));
        pixels[offset] = 20;
        assert!(!matches_pattern(&pixels, 16 * 4, 16, pattern));
    }
}
