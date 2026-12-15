use std::time::Duration;

use calloop::{
    EventLoop,
    timer::{TimeoutAction, Timer},
};
use calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::{
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm},
};
use wayland_protocols::ext::{
    image_capture_source::v1::client::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

#[derive(Clone, Copy)]
pub enum PixelFormat {
    Rgba8,
    Bgra8,
    Rgb10A2,
    Bgr10A2,
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub y_invert: bool,
    size: usize,
    pool: SlotPool,
    buffer: Buffer,
}

impl CapturedFrame {
    pub fn data(&mut self) -> &[u8] {
        let slot = self.buffer.slot();
        &self.pool.raw_data_mut(&slot)[..self.size]
    }

    pub fn pixel_at(&mut self, x: u32, y: u32) -> Option<(u8, u8, u8)> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let px = x.min(self.width - 1) as usize;
        let py = y.min(self.height - 1) as usize;
        let row = if self.y_invert {
            (self.height as usize - 1) - py
        } else {
            py
        };
        let off = row * self.stride as usize + px * 4;
        let fmt = self.format;
        let bytes = self.data();
        if off + 4 > bytes.len() {
            return None;
        }

        let raw: [u8; 4] = bytes[off..off + 4].try_into().ok()?;
        Some(decode_pixel(fmt, raw))
    }
}

fn decode_pixel(format: PixelFormat, bytes: [u8; 4]) -> (u8, u8, u8) {
    match format {
        PixelFormat::Rgba8 => (bytes[0], bytes[1], bytes[2]),
        PixelFormat::Bgra8 => (bytes[2], bytes[1], bytes[0]),
        PixelFormat::Rgb10A2 => {
            let v = u32::from_le_bytes(bytes);
            (
                (((v & 0x3ff) * 255 + 511) / 1023) as u8,
                ((((v >> 10) & 0x3ff) * 255 + 511) / 1023) as u8,
                ((((v >> 20) & 0x3ff) * 255 + 511) / 1023) as u8,
            )
        }
        PixelFormat::Bgr10A2 => {
            let v = u32::from_le_bytes(bytes);
            (
                ((((v >> 20) & 0x3ff) * 255 + 511) / 1023) as u8,
                ((((v >> 10) & 0x3ff) * 255 + 511) / 1023) as u8,
                (((v & 0x3ff) * 255 + 511) / 1023) as u8,
            )
        }
    }
}

fn map_shm_format(fmt: wl_shm::Format) -> Option<PixelFormat> {
    match fmt {
        wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => Some(PixelFormat::Bgra8),
        wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => Some(PixelFormat::Rgba8),
        wl_shm::Format::Argb2101010 | wl_shm::Format::Xrgb2101010 => Some(PixelFormat::Bgr10A2),
        wl_shm::Format::Abgr2101010 | wl_shm::Format::Xbgr2101010 => Some(PixelFormat::Rgb10A2),
        _ => None,
    }
}

struct BufferInfo {
    wl_format: wl_shm::Format,
    pixel_format: PixelFormat,
    width: u32,
    height: u32,
    stride: u32,
}

struct CaptureState {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    info: Option<BufferInfo>,
    ext_size: Option<(u32, u32)>,
    ext_format: Option<(wl_shm::Format, PixelFormat)>,
    pool: Option<SlotPool>,
    buffer: Option<Buffer>,
    y_invert: bool,
    ready: bool,
    done: bool,
    error: Option<String>,
}

impl CaptureState {
    fn alloc_buffer(&mut self, info: &BufferInfo) -> Result<(), String> {
        let size = (info.stride as usize) * (info.height as usize);
        let mut pool =
            SlotPool::new(size, &self.shm).map_err(|e| format!("wl_shm pool init: {e}"))?;
        let (buffer, _) = pool
            .create_buffer(
                info.width as i32,
                info.height as i32,
                info.stride as i32,
                info.wl_format,
            )
            .map_err(|e| format!("wl_shm buffer alloc: {e}"))?;
        self.pool = Some(pool);
        self.buffer = Some(buffer);
        Ok(())
    }

    fn start_wlr_copy(&mut self, frame: &ZwlrScreencopyFrameV1) {
        if self.pool.is_some() {
            return;
        }
        let Some(info) = self.info.as_ref() else {
            self.error = Some("compositor offered no supported shm pixel format".into());
            self.done = true;
            frame.destroy();
            return;
        };
        let info_copy = BufferInfo {
            wl_format: info.wl_format,
            pixel_format: info.pixel_format,
            width: info.width,
            height: info.height,
            stride: info.stride,
        };
        if let Err(e) = self.alloc_buffer(&info_copy) {
            self.error = Some(e);
            self.done = true;
            frame.destroy();
            return;
        }
        frame.copy(self.buffer.as_ref().unwrap().wl_buffer());
    }

    fn start_ext_copy(&mut self, session: &ExtImageCopyCaptureSessionV1, qh: &QueueHandle<Self>) {
        if self.pool.is_some() {
            return;
        }
        let (Some((width, height)), Some((wl_format, pixel_format))) =
            (self.ext_size, self.ext_format)
        else {
            self.error = Some("ext-image-copy-capture offered no supported shm format".into());
            self.done = true;
            session.destroy();
            return;
        };

        let info = BufferInfo {
            wl_format,
            pixel_format,
            width,
            height,
            stride: width * 4,
        };
        if let Err(e) = self.alloc_buffer(&info) {
            self.error = Some(e);
            self.done = true;
            session.destroy();
            return;
        }
        self.info = Some(info);

        let frame = session.create_frame(qh, ());
        frame.attach_buffer(self.buffer.as_ref().unwrap().wl_buffer());
        frame.damage_buffer(0, 0, width as i32, height as i32);
        frame.capture();
    }
}

pub fn capture_screen(target_output: Option<&str>) -> Result<CapturedFrame, String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("capture Wayland connect: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<CaptureState>(&conn)
        .map_err(|e| format!("capture registry init: {e}"))?;
    let qh = queue.handle();

    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm unavailable: {e}"))?;
    let output_state = OutputState::new(&globals, &qh);

    let mut state = CaptureState {
        registry_state: RegistryState::new(&globals),
        output_state,
        shm,
        info: None,
        ext_size: None,
        ext_format: None,
        pool: None,
        buffer: None,
        y_invert: false,
        ready: false,
        done: false,
        error: None,
    };

    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("output roundtrip failed: {e}"))?;

    let output = target_output
        .and_then(|name| {
            state.output_state.outputs().find(|out| {
                state
                    .output_state
                    .info(out)
                    .and_then(|info| info.name)
                    .as_deref()
                    == Some(name)
            })
        })
        .or_else(|| state.output_state.outputs().next())
        .ok_or_else(|| "no Wayland output found".to_string())?;

    let ext_source_mgr = globals.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ());
    let ext_copy_mgr = globals.bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ());

    let mut _ext_objects = None;
    let mut _wlr_frame = None;

    if let (Ok(src_mgr), Ok(copy_mgr)) = (ext_source_mgr, ext_copy_mgr) {
        let source = src_mgr.create_source(&output, &qh, ());
        let session = copy_mgr.create_session(&source, Options::empty(), &qh, ());
        _ext_objects = Some((src_mgr, copy_mgr, source, session));
    } else {
        let wlr_mgr: ZwlrScreencopyManagerV1 = globals.bind(&qh, 1..=3, ()).map_err(|_| {
            "neither ext-image-copy-capture-v1 nor zwlr_screencopy_manager_v1 is available"
                .to_string()
        })?;
        _wlr_frame = Some(wlr_mgr.capture_output(0, &output, &qh, ()));
    }
    let _ = conn.flush();

    let mut event_loop: EventLoop<CaptureState> =
        EventLoop::try_new().map_err(|e| format!("capture event loop init: {e}"))?;
    let handle = event_loop.handle();

    WaylandSource::new(conn, queue)
        .insert(handle.clone())
        .map_err(|e| format!("capture WaylandSource insert: {e}"))?;

    handle
        .insert_source(
            Timer::from_duration(Duration::from_secs(2)),
            |_, _, st: &mut CaptureState| {
                if !st.done {
                    st.error = Some("screen capture timed out after 2s".into());
                    st.done = true;
                }
                TimeoutAction::Drop
            },
        )
        .map_err(|e| format!("capture timeout insert: {e}"))?;

    while !state.done {
        event_loop
            .dispatch(None, &mut state)
            .map_err(|e| format!("capture dispatch failed: {e}"))?;
    }

    if let Some((_, _, source, session)) = _ext_objects {
        session.destroy();
        source.destroy();
    }

    if let Some(err) = state.error {
        return Err(err);
    }
    if !state.ready {
        return Err("screen capture failed".into());
    }

    let info = state
        .info
        .ok_or_else(|| "missing buffer info".to_string())?;
    let pool = state.pool.ok_or_else(|| "missing shm pool".to_string())?;
    let buffer = state
        .buffer
        .ok_or_else(|| "missing shm buffer".to_string())?;
    let size = (info.stride as usize) * (info.height as usize);

    Ok(CapturedFrame {
        width: info.width,
        height: info.height,
        stride: info.stride,
        format: info.pixel_format,
        y_invert: state.y_invert,
        size,
        pool,
        buffer,
    })
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for CaptureState {
    fn event(
        _: &mut Self,
        _: &ExtOutputImageCaptureSourceManagerV1,
        _: <ExtOutputImageCaptureSourceManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCaptureSourceV1, ()> for CaptureState {
    fn event(
        _: &mut Self,
        _: &ExtImageCaptureSourceV1,
        _: <ExtImageCaptureSourceV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for CaptureState {
    fn event(
        _: &mut Self,
        _: &ExtImageCopyCaptureManagerV1,
        _: <ExtImageCopyCaptureManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        session: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;

        match event {
            Event::BufferSize { width, height } => {
                state.ext_size = Some((width, height));
            }
            Event::ShmFormat {
                format: WEnum::Value(fmt),
            } => {
                if let Some(pf) = map_shm_format(fmt) {
                    let prefer = match state.ext_format {
                        None => true,
                        Some((_, existing)) => {
                            matches!(existing, PixelFormat::Rgb10A2 | PixelFormat::Bgr10A2)
                        }
                    };
                    if prefer {
                        state.ext_format = Some((fmt, pf));
                    }
                }
            }
            Event::Done => state.start_ext_copy(session, qh),
            Event::Stopped if !state.ready => {
                state.error = Some("ext-image-copy-capture session stopped".into());
                state.done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;

        match event {
            Event::Ready => {
                state.ready = true;
                state.done = true;
                frame.destroy();
            }
            Event::Failed { reason } => {
                state.error = Some(format!("ext-image-copy-capture failed: {reason:?}"));
                state.done = true;
                frame.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for CaptureState {
    fn event(
        _: &mut Self,
        _: &ZwlrScreencopyManagerV1,
        _: <ZwlrScreencopyManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;

        match event {
            Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } => {
                if let Some(pixel_format) = map_shm_format(fmt) {
                    let should_replace = match &state.info {
                        None => true,
                        Some(existing) => matches!(
                            existing.pixel_format,
                            PixelFormat::Rgb10A2 | PixelFormat::Bgr10A2
                        ),
                    };
                    if should_replace {
                        state.info = Some(BufferInfo {
                            wl_format: fmt,
                            pixel_format,
                            width,
                            height,
                            stride,
                        });
                    }
                    if frame.version() < 3 {
                        state.start_wlr_copy(frame);
                    }
                }
            }
            Event::BufferDone => state.start_wlr_copy(frame),
            Event::Flags {
                flags: WEnum::Value(f),
            } => {
                state.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            Event::Ready { .. } => {
                state.ready = true;
                state.done = true;
                frame.destroy();
            }
            Event::Failed => {
                state.error = Some("compositor reported screencopy failure".into());
                state.done = true;
                frame.destroy();
            }
            _ => {}
        }
    }
}

impl ShmHandler for CaptureState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl OutputHandler for CaptureState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for CaptureState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_registry!(CaptureState);
delegate_dispatch2!(CaptureState);

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(lo: u32, mid: u32, hi: u32) -> [u8; 4] {
        (lo | (mid << 10) | (hi << 20) | (3 << 30)).to_le_bytes()
    }

    #[test]
    fn rgba8_is_passthrough() {
        assert_eq!(
            decode_pixel(PixelFormat::Rgba8, [0x10, 0x20, 0x30, 0xFF]),
            (0x10, 0x20, 0x30)
        );
    }

    #[test]
    fn bgra8_swaps_red_and_blue() {
        assert_eq!(
            decode_pixel(PixelFormat::Bgra8, [0x10, 0x20, 0x30, 0xFF]),
            (0x30, 0x20, 0x10)
        );
    }

    #[test]
    fn rgb10a2_has_red_in_low_bits() {
        assert_eq!(
            decode_pixel(PixelFormat::Rgb10A2, pack(1023, 0, 512)),
            (255, 0, 128)
        );
    }

    #[test]
    fn bgr10a2_has_red_in_high_bits() {
        assert_eq!(
            decode_pixel(PixelFormat::Bgr10A2, pack(512, 0, 1023)),
            (255, 0, 128)
        );
    }

    #[test]
    fn ten_bit_extremes_map_to_full_range() {
        assert_eq!(decode_pixel(PixelFormat::Rgb10A2, pack(0, 0, 0)), (0, 0, 0));
        assert_eq!(
            decode_pixel(PixelFormat::Rgb10A2, pack(1023, 1023, 1023)),
            (255, 255, 255)
        );
    }
}
