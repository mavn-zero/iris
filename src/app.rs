use std::{
    ffi::c_void,
    io::{self, Write},
    time::Instant,
};

use std::process::{Command, Stdio};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, FrameCallbackData},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, PointerEvent, PointerEventKind, PointerHandler,
        },
    },
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::{self, ZwpPointerGesturesV1},
};

use crate::{
    capture::CapturedFrame,
    gl::{DrawParams, GlRenderer},
};

// Visual speed inside the lens while Ctrl is held (0.15 = ~17 mouse px per source px at 2.5x).
const CTRL_PRECISION: f32 = 0.15;

#[derive(Clone, Copy)]
pub struct Config {
    pub zoom: f32,
    pub radius: f32,
    pub glass: bool,
    pub dim: f32,
    pub pick: bool,
    pub copy: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            zoom: 2.5,
            radius: 170.0,
            glass: true,
            dim: 0.06,
            pick: false,
            copy: false,
        }
    }
}

fn copy_to_clipboard(text: &str) {
    if let Err(e) = Command::new("wl-copy")
        .arg("--")
        .arg(text)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
    {
        eprintln!("iris: failed to run wl-copy: {e}");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    WaitingForCursor,
    HidingCursor(u8),
    Opening,
    Open,
    Closing,
}

struct Spring {
    pos: f32,
    vel: f32,
}

impl Spring {
    fn step(&mut self, target: f32, stiffness: f32, damping: f32, dt: f32) {
        let half = dt * 0.5;
        for _ in 0..2 {
            let acc = (target - self.pos) * stiffness - self.vel * damping;
            self.vel += acc * half;
            self.pos += self.vel * half;
        }
    }
}

pub struct Iris {
    pub registry_state: RegistryState,
    pub seat_state: SeatState,
    pub output_state: OutputState,
    renderer: Option<GlRenderer>,
    pub layer: LayerSurface,
    pub qh: QueueHandle<Self>,
    pub display_ptr: *mut c_void,

    captured: Option<CapturedFrame>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    pointer_gestures: Option<ZwpPointerGesturesV1>,
    pinch_gesture: Option<ZwpPointerGesturePinchV1>,
    output_name: Option<String>,

    width: u32,
    height: u32,
    scale: i32,

    default_cfg: Config,
    phase: Phase,
    open_spring: Spring,
    last_tick: Instant,
    last_motion: Instant,

    cursor: [f32; 2],
    lens_pos: [f32; 2],
    ctrl_offset: [f32; 2],
    smooth_vel: [f32; 2],
    pinned: bool,
    dragging: bool,
    shift_held: bool,
    ctrl_held: bool,

    pinch_start_zoom: f32,
    pinch_start_radius: f32,
    pinch_resize_mode: bool,

    radius: f32,
    target_radius: f32,
    zoom: f32,
    target_zoom: f32,
    glass: f32,
    target_glass: f32,

    frame_pending: bool,
    dirty: bool,
    pub picked: bool,
    pub error: Option<String>,
    pub exit: bool,
}

impl Iris {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry_state: RegistryState,
        seat_state: SeatState,
        output_state: OutputState,
        layer: LayerSurface,
        qh: QueueHandle<Self>,
        display_ptr: *mut c_void,
        pointer_gestures: Option<ZwpPointerGesturesV1>,
        cfg: Config,
    ) -> Self {
        let glass = if cfg.glass { 1.0 } else { 0.0 };
        let now = Instant::now();
        Self {
            registry_state,
            seat_state,
            output_state,
            renderer: None,
            layer,
            qh,
            display_ptr,
            captured: None,
            keyboard: None,
            pointer: None,
            pointer_gestures,
            pinch_gesture: None,
            output_name: None,
            width: 0,
            height: 0,
            scale: 1,
            default_cfg: cfg,
            phase: Phase::WaitingForCursor,
            open_spring: Spring { pos: 0.0, vel: 0.0 },
            last_tick: now,
            last_motion: now,
            cursor: [0.0, 0.0],
            lens_pos: [0.0, 0.0],
            ctrl_offset: [0.0, 0.0],
            smooth_vel: [0.0, 0.0],
            pinned: false,
            dragging: false,
            shift_held: false,
            ctrl_held: false,
            pinch_start_zoom: cfg.zoom,
            pinch_start_radius: cfg.radius,
            pinch_resize_mode: false,
            radius: cfg.radius,
            target_radius: cfg.radius,
            zoom: cfg.zoom,
            target_zoom: cfg.zoom,
            glass,
            target_glass: glass,
            frame_pending: false,
            dirty: false,
            picked: false,
            error: None,
            exit: false,
        }
    }

    pub fn timeout_waiting_for_cursor(&mut self) {
        if self.phase == Phase::WaitingForCursor && !self.exit {
            self.error = Some("timed out waiting for pointer enter".into());
            self.exit = true;
        }
    }

    pub fn begin_close(&mut self) {
        match self.phase {
            Phase::WaitingForCursor | Phase::HidingCursor(_) => self.exit = true,
            Phase::Opening | Phase::Open => {
                self.phase = Phase::Closing;
                self.open_spring.vel = self.open_spring.vel.min(-2.0);
                self.last_tick = Instant::now();
                self.request_draw();
            }
            Phase::Closing => {}
        }
    }

    fn ctrl_scale(&self) -> f32 {
        CTRL_PRECISION / self.zoom.max(1.0)
    }

    fn clamp_lens_pos(&self, pos: [f32; 2]) -> [f32; 2] {
        let max_x = (self.width as f32 - 1.0).max(0.0);
        let max_y = (self.height as f32 - 1.0).max(0.0);
        [pos[0].clamp(0.0, max_x), pos[1].clamp(0.0, max_y)]
    }

    fn toggle_pin(&mut self) {
        self.pinned = !self.pinned;
        self.dragging = false;
        if !self.pinned {
            self.lens_pos = self.cursor;
            self.ctrl_offset = [0.0, 0.0];
        }
        self.request_draw();
    }

    fn pick_color(&mut self) {
        if !self.default_cfg.pick || self.picked || self.phase == Phase::Closing {
            return;
        }
        let Some(frame) = self.captured.as_mut() else {
            return;
        };
        let sx = (self.lens_pos[0] / self.width.max(1) as f32).clamp(0.0, 1.0);
        let sy = (self.lens_pos[1] / self.height.max(1) as f32).clamp(0.0, 1.0);
        let px = (sx * frame.width as f32) as u32;
        let py = (sy * frame.height as f32) as u32;

        if let Some((r, g, b)) = frame.pixel_at(px, py) {
            let hex = format!("#{r:02X}{g:02X}{b:02X}");
            let _ = writeln!(io::stdout(), "{hex}");
            if self.default_cfg.copy {
                copy_to_clipboard(&hex);
            }
            self.picked = true;
            self.begin_close();
        }
    }

    fn handle_zoom_key(&mut self, keysym: Keysym) {
        match keysym {
            Keysym::equal | Keysym::plus | Keysym::KP_Add => {
                self.target_zoom = (self.target_zoom + 0.35).clamp(1.2, 8.0);
                self.request_draw();
            }
            Keysym::minus | Keysym::KP_Subtract => {
                self.target_zoom = (self.target_zoom - 0.35).clamp(1.2, 8.0);
                self.request_draw();
            }
            _ => {}
        }
    }

    fn record_lens_move(&mut self, new_pos: [f32; 2]) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_motion).as_secs_f32();
        self.last_motion = now;

        if dt > 0.0005 && dt < 0.1 {
            let inst_vx = (new_pos[0] - self.lens_pos[0]) / dt;
            let inst_vy = (new_pos[1] - self.lens_pos[1]) / dt;
            let alpha = 1.0 - (-22.0 * dt).exp();
            self.smooth_vel[0] += (inst_vx - self.smooth_vel[0]) * alpha;
            self.smooth_vel[1] += (inst_vy - self.smooth_vel[1]) * alpha;
        }
        self.lens_pos = new_pos;
    }

    fn is_animating(&self) -> bool {
        matches!(self.phase, Phase::Opening | Phase::Closing)
            || (self.radius - self.target_radius).abs() > 0.15
            || (self.zoom - self.target_zoom).abs() > 0.002
            || (self.glass - self.target_glass).abs() > 0.002
            || (self.smooth_vel[0].abs() + self.smooth_vel[1].abs()) > 4.0
    }

    fn request_draw(&mut self) {
        if self.renderer.is_none() || self.exit {
            return;
        }
        if self.frame_pending {
            self.dirty = true;
        } else {
            self.draw();
        }
    }

    fn draw(&mut self) {
        let Some(renderer) = self.renderer.as_ref() else {
            return;
        };

        if matches!(self.phase, Phase::WaitingForCursor | Phase::HidingCursor(_)) {
            let surface = self.layer.wl_surface();
            surface.frame(&self.qh, FrameCallbackData(surface.clone()));
            self.frame_pending = true;
            self.dirty = false;
            if let Err(e) = renderer.draw_transparent() {
                self.error = Some(e);
                self.exit = true;
            }
            return;
        }

        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.033);
        self.last_tick = now;

        let smooth = 1.0 - (-28.0 * dt).exp();
        self.radius += (self.target_radius - self.radius) * smooth;
        self.zoom += (self.target_zoom - self.zoom) * smooth;
        self.glass += (self.target_glass - self.glass) * smooth;

        let since_motion = now.duration_since(self.last_motion).as_secs_f32();
        if since_motion > 0.012 {
            let decay = (-18.0 * dt).exp();
            self.smooth_vel[0] *= decay;
            self.smooth_vel[1] *= decay;
        }

        match self.phase {
            Phase::WaitingForCursor | Phase::HidingCursor(_) => {}
            Phase::Opening => {
                self.open_spring.step(1.0, 680.0, 36.0, dt);
                if (1.0 - self.open_spring.pos).abs() < 0.002 && self.open_spring.vel.abs() < 0.02 {
                    self.open_spring.pos = 1.0;
                    self.open_spring.vel = 0.0;
                    self.phase = Phase::Open;
                }
            }
            Phase::Open => {
                self.open_spring.pos = 1.0;
            }
            Phase::Closing => {
                self.open_spring.step(0.0, 900.0, 48.0, dt);
                if self.open_spring.pos <= 0.008 {
                    self.exit = true;
                    return;
                }
            }
        }

        let open_pos = self.open_spring.pos.max(0.0);
        let open_clamped = open_pos.min(1.0);
        let scale = self.scale as f32;

        let params = DrawParams {
            width: (self.width as i32 * self.scale).max(1),
            height: (self.height as i32 * self.scale).max(1),
            cursor: [self.lens_pos[0] * scale, self.lens_pos[1] * scale],
            vel: [self.smooth_vel[0] * scale, self.smooth_vel[1] * scale],
            radius: self.radius * open_pos * scale,
            zoom: 1.0 + (self.zoom - 1.0) * open_clamped,
            open: open_clamped,
            glass: self.glass,
            dim: self.default_cfg.dim,
            pick: self.default_cfg.pick,
        };

        let surface = self.layer.wl_surface();
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        self.frame_pending = true;
        self.dirty = false;

        if let Err(e) = renderer.draw(&params) {
            self.error = Some(e);
            self.exit = true;
        }
    }
}

impl CompositorHandler for Iris {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if surface != self.layer.wl_surface() {
            return;
        }
        self.scale = new_factor.max(1);
        surface.set_buffer_scale(self.scale);
        if let Some(renderer) = &self.renderer {
            renderer.resize(
                self.width as i32 * self.scale,
                self.height as i32 * self.scale,
            );
            self.request_draw();
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;

        if let Phase::HidingCursor(remaining) = self.phase {
            if remaining > 1 {
                self.phase = Phase::HidingCursor(remaining - 1);
                self.draw();
            } else {
                match crate::capture::capture_screen(self.output_name.as_deref()) {
                    Ok(mut captured) => {
                        if let Some(renderer) = self.renderer.as_mut() {
                            if let Err(e) = renderer.upload_frame(&mut captured) {
                                self.error = Some(e);
                                self.exit = true;
                                return;
                            }
                        }
                        if self.default_cfg.pick {
                            self.captured = Some(captured);
                        }
                        self.phase = Phase::Opening;
                        self.open_spring = Spring { pos: 0.0, vel: 1.5 };
                        self.last_tick = Instant::now();
                        self.draw();
                    }
                    Err(e) => {
                        self.error = Some(format!("capture failed: {e}"));
                        self.exit = true;
                    }
                }
            }
            return;
        }

        if (self.is_animating() || self.dirty) && !self.exit {
            self.draw();
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.layer.wl_surface() {
            self.output_name = self.output_state.info(output).and_then(|i| i.name);
        }
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for Iris {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        self.width = configure.new_size.0.max(1);
        self.height = configure.new_size.1.max(1);
        layer.wl_surface().set_buffer_scale(self.scale);

        let phys_w = self.width as i32 * self.scale;
        let phys_h = self.height as i32 * self.scale;

        match &self.renderer {
            Some(renderer) => renderer.resize(phys_w, phys_h),
            None => match GlRenderer::new(self.display_ptr, layer.wl_surface(), phys_w, phys_h) {
                Ok(renderer) => self.renderer = Some(renderer),
                Err(e) => {
                    self.error = Some(e);
                    self.exit = true;
                    return;
                }
            },
        }
        self.request_draw();
    }
}

impl SeatHandler for Iris {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat_state.get_keyboard(qh, &seat, None).ok();
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
            if let (Some(pg), Some(ptr)) = (&self.pointer_gestures, &self.pointer) {
                self.pinch_gesture = Some(pg.get_pinch_gesture(ptr, qh, ()));
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(kb) = self.keyboard.take() {
                kb.release();
            }
        }
        if capability == Capability::Pointer {
            if let Some(pinch) = self.pinch_gesture.take() {
                pinch.destroy();
            }
            if let Some(ptr) = self.pointer.take() {
                ptr.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for Iris {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        match event.keysym {
            Keysym::Escape | Keysym::q | Keysym::Q => self.begin_close(),
            Keysym::p | Keysym::P => self.toggle_pin(),
            Keysym::c | Keysym::C => self.pick_color(),
            Keysym::g | Keysym::G => {
                self.target_glass = if self.target_glass > 0.5 { 0.0 } else { 1.0 };
                self.request_draw();
            }
            Keysym::_0 => {
                self.target_zoom = self.default_cfg.zoom;
                self.target_radius = self.default_cfg.radius;
                self.request_draw();
            }
            ks => self.handle_zoom_key(ks),
        }
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_zoom_key(event.keysym);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.shift_held = modifiers.shift;
        self.ctrl_held = modifiers.ctrl;
    }
}

impl PointerHandler for Iris {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let mut changed = false;

        for ev in events {
            if &ev.surface != self.layer.wl_surface() {
                continue;
            }
            match ev.kind {
                PointerEventKind::Enter { serial } => {
                    pointer.set_cursor(serial, None, 0, 0);
                    let _ = conn.flush();
                    let pos = [ev.position.0 as f32, ev.position.1 as f32];
                    self.cursor = pos;
                    if !self.pinned {
                        self.lens_pos = pos;
                        self.ctrl_offset = [0.0, 0.0];
                        self.last_motion = Instant::now();
                    }
                    if self.phase == Phase::WaitingForCursor {
                        self.phase = Phase::HidingCursor(1);
                    }
                    changed = true;
                }
                PointerEventKind::Motion { .. } => {
                    let pos = [ev.position.0 as f32, ev.position.1 as f32];
                    let dx = pos[0] - self.cursor[0];
                    let dy = pos[1] - self.cursor[1];
                    self.cursor = pos;

                    if !self.pinned {
                        let new_lens = if self.ctrl_held {
                            let scale = self.ctrl_scale();
                            let next = self.clamp_lens_pos([
                                self.lens_pos[0] + dx * scale,
                                self.lens_pos[1] + dy * scale,
                            ]);
                            self.ctrl_offset = [next[0] - pos[0], next[1] - pos[1]];
                            next
                        } else {
                            if self.ctrl_offset[0] != 0.0 || self.ctrl_offset[1] != 0.0 {
                                let dist = dx.hypot(dy);
                                let decay = (-dist / 45.0).exp();
                                self.ctrl_offset[0] *= decay;
                                self.ctrl_offset[1] *= decay;
                                if self.ctrl_offset[0].hypot(self.ctrl_offset[1]) < 0.25 {
                                    self.ctrl_offset = [0.0, 0.0];
                                }
                            }
                            self.clamp_lens_pos([
                                pos[0] + self.ctrl_offset[0],
                                pos[1] + self.ctrl_offset[1],
                            ])
                        };
                        self.record_lens_move(new_lens);
                        changed = true;
                    } else if self.dragging {
                        let scale = if self.ctrl_held {
                            self.ctrl_scale()
                        } else {
                            1.0
                        };
                        let new_lens = self.clamp_lens_pos([
                            self.lens_pos[0] + dx * scale,
                            self.lens_pos[1] + dy * scale,
                        ]);
                        self.record_lens_move(new_lens);
                        changed = true;
                    }
                }
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    if self.pinned {
                        self.dragging = true;
                    } else if self.default_cfg.pick {
                        self.pick_color();
                    }
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                    self.dragging = false;
                }
                PointerEventKind::Press { button, .. } if button == BTN_RIGHT => {
                    self.begin_close();
                }
                PointerEventKind::Press { button, .. } if button == BTN_MIDDLE => {
                    self.toggle_pin();
                }
                PointerEventKind::Axis {
                    vertical, source, ..
                } => {
                    let raw = if vertical.discrete != 0 {
                        vertical.discrete as f32
                    } else {
                        vertical.absolute as f32 / 15.0
                    };
                    let step = if matches!(source, Some(wl_pointer::AxisSource::Wheel)) {
                        raw
                    } else {
                        -raw
                    };
                    if self.shift_held {
                        self.target_radius = (self.target_radius + step * 18.0).clamp(80.0, 460.0);
                    } else {
                        self.target_zoom = (self.target_zoom * 1.15_f32.powf(step)).clamp(1.2, 8.0);
                    }
                    changed = true;
                }
                _ => {}
            }
        }

        if changed {
            self.request_draw();
        }
    }
}

impl Dispatch<ZwpPointerGesturesV1, ()> for Iris {
    fn event(
        _: &mut Self,
        _: &ZwpPointerGesturesV1,
        _: zwp_pointer_gestures_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for Iris {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGesturePinchV1,
        event: zwp_pointer_gesture_pinch_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_pointer_gesture_pinch_v1::Event;

        match event {
            Event::Begin { .. } => {
                state.pinch_start_zoom = state.target_zoom;
                state.pinch_start_radius = state.target_radius;
                state.pinch_resize_mode = state.shift_held;
            }
            Event::Update { scale, .. } => {
                let s = scale as f32;
                if state.pinch_resize_mode {
                    state.target_radius = (state.pinch_start_radius * s).clamp(80.0, 460.0);
                } else {
                    state.target_zoom = (state.pinch_start_zoom * s).clamp(1.2, 8.0);
                }
                state.request_draw();
            }
            Event::End { cancelled, .. } if cancelled != 0 => {
                state.target_zoom = state.pinch_start_zoom;
                state.target_radius = state.pinch_start_radius;
                state.request_draw();
            }
            _ => {}
        }
    }
}

impl OutputHandler for Iris {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for Iris {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(Iris);
delegate_dispatch2!(Iris);
