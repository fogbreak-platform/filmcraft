//! Multi-mount `MountHandle`, `SliceApp` panel slice routing, `selection.hitTest`, and
//! `beforeStop.readbackReceipt` for Fogbreak Film (`fogbreak-film`).

use std::cell::RefCell;
use std::rc::Rc;

use filmcraft_project::TrackKind;
use filmcraft_ui_egui::{AudioOut as _, dock::PanelKind};
use fogbreak_craft_mount::{
    AUDIO_HOST_SAMPLE_RATE_HZ, HitTarget, HitTestBox, HitTestResult, MountHandleRecord,
    MountLifecycleState, MountOptions, MountRegistry, PanelSlice, REQUIRES_COOP_COEP,
    ReadbackVerifiedReceipt, SliceApp, ViewportInputMap,
};
use fogbreak_craft_theme::EmbeddedChrome;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::HtmlCanvasElement;

use crate::host_bridge::{self, HostContext};
use crate::web::WebApp;

pub const ENGINE_ID: &str = "fogbreak-film";

thread_local! {
    static REGISTRY: RefCell<MountRegistry> = RefCell::new(MountRegistry::default());
    static PRIMARY_APP: RefCell<Option<Rc<RefCell<WebApp>>>> = const { RefCell::new(None) };
    static PRIMARY_HOST: RefCell<Option<HostContext>> = const { RefCell::new(None) };
    static PRIMARY_HANDLE_ID: RefCell<Option<String>> = const { RefCell::new(None) };
    static LOGIC_OWNER_HANDLE: RefCell<Option<String>> = const { RefCell::new(None) };
    static SLICE_VIEWS: RefCell<Vec<Rc<RefCell<FilmSliceView>>>> = const { RefCell::new(Vec::new()) };
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
}

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

/// Initializes or reuses the singleton shared WebGPU/WebGL2 device and returns
/// `WgpuSetupExisting` for `eframe::egui_wgpu::WgpuSetup::Existing`.
pub async fn ensure_existing_wgpu(
    canvas: &HtmlCanvasElement,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    if let Some(cached) = SHARED_WGPU.with(|cell| cell.borrow().clone()) {
        return Ok(cached);
    }
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends: eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL,
        display: Some(Box::new(WebDisplay)),
        ..eframe::wgpu::InstanceDescriptor::new_without_display_handle().with_env()
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu adapter: {e}"))?;
    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let max_tex = 8192.min(adapter.limits().max_texture_dimension_2d);
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: max_tex,
        ..base_limits
    };
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-film-wgpu-device"),
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;
    drop(surface);
    let existing = eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    };
    SHARED_WGPU.with(|cell| {
        *cell.borrow_mut() = Some(existing.clone());
    });
    Ok(existing)
}

/// Normalizes a requested `PanelSlice` to the slices supported by Fogbreak Film.
pub fn normalize_slice(slice: PanelSlice) -> PanelSlice {
    match slice {
        PanelSlice::Full
        | PanelSlice::Timeline
        | PanelSlice::Viewport
        | PanelSlice::Waveform
        | PanelSlice::Inspector
        | PanelSlice::Layers => slice,
        _ => PanelSlice::Full,
    }
}

pub fn panel_kind_for_slice(slice: PanelSlice) -> Option<PanelKind> {
    match normalize_slice(slice) {
        PanelSlice::Full => None,
        PanelSlice::Timeline | PanelSlice::Layers => Some(PanelKind::Timeline),
        PanelSlice::Viewport => Some(PanelKind::Program),
        PanelSlice::Waveform => Some(PanelKind::AudioClipMixer),
        PanelSlice::Inspector => Some(PanelKind::EffectControls),
        _ => None,
    }
}

/// Applies `panel_slice` and `embedded_chrome` state to the shared `WebApp`.
pub fn apply_slice_and_chrome(web: &mut WebApp, slice: PanelSlice, chrome: EmbeddedChrome) {
    let normalized = normalize_slice(slice);
    web.panel_slice = normalized;
    web.chrome = chrome;
    let suppress = chrome.suppress_native_menus();
    web.app.ui.show_menu_bar = !suppress;
    web.app.ui.show_header = chrome.show_title_bar;
    web.app.ui.show_status_bar = chrome.show_status_bar;
    if let Some(pk) = panel_kind_for_slice(normalized) {
        web.app.show_panel(pk);
        web.app.ui.keys.maximized = Some(pk);
    } else {
        web.app.ui.keys.maximized = None;
    }
}

/// Registers the primary shared `Rc<RefCell<WebApp>>` and `HostContext` once initialized.
pub fn register_primary(web: Rc<RefCell<WebApp>>, host: HostContext) {
    PRIMARY_APP.with(|cell| *cell.borrow_mut() = Some(web));
    PRIMARY_HOST.with(|cell| *cell.borrow_mut() = Some(host));
}

pub fn primary_app() -> Option<Rc<RefCell<WebApp>>> {
    PRIMARY_APP.with(|cell| cell.borrow().clone())
}

pub fn primary_host() -> Option<HostContext> {
    PRIMARY_HOST.with(|cell| cell.borrow().clone())
}

fn is_handle_mounted(handle_id: &str) -> bool {
    REGISTRY.with(|r| {
        r.borrow()
            .get(handle_id)
            .is_some_and(|rec| rec.state == MountLifecycleState::Mounted)
    })
}

pub fn is_active_logic_owner(handle_id: &str) -> bool {
    LOGIC_OWNER_HANDLE.with(|cell| {
        let mut owner = cell.borrow_mut();
        match owner.as_deref() {
            Some(current) if current == handle_id => true,
            Some(current) if is_handle_mounted(current) => false,
            _ => {
                *owner = Some(handle_id.to_string());
                true
            }
        }
    })
}

pub fn is_active_primary_owner() -> bool {
    let hid = PRIMARY_HANDLE_ID.with(|cell| cell.borrow().clone());
    match hid {
        Some(id) => is_active_logic_owner(&id),
        None => true,
    }
}

pub fn primary_slice_and_chrome() -> Option<(PanelSlice, EmbeddedChrome)> {
    let hid = PRIMARY_HANDLE_ID.with(|cell| cell.borrow().clone())?;
    SLICE_VIEWS.with(|list| {
        list.borrow()
            .iter()
            .find(|v| v.borrow().handle_id == hid)
            .map(|v| {
                let vb = v.borrow();
                (vb.slice, vb.chrome)
            })
    })
}

/// `SliceApp` implementation sharing the primary `Rc<RefCell<WebApp>>` across panel slice views.
pub struct FilmSliceView {
    pub handle_id: String,
    pub slice: PanelSlice,
    pub chrome: EmbeddedChrome,
    pub canvas: Option<HtmlCanvasElement>,
    pub primary: Option<Rc<RefCell<WebApp>>>,
    pub runner: Option<eframe::WebRunner>,
    pub egui_ctx: Option<egui::Context>,
    pub parked: bool,
    pub disposed: bool,
}

impl FilmSliceView {
    fn sync_primary(&mut self) {
        if self.primary.is_none() {
            self.primary = primary_app();
        }
    }
}

impl SliceApp for FilmSliceView {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.slice
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        self.slice = normalize_slice(slice);
        self.sync_primary();
        let is_primary = PRIMARY_HANDLE_ID.with(|p| p.borrow().as_deref() == Some(&self.handle_id));
        if is_primary
            && let Some(primary) = &self.primary
            && let Ok(mut web) = primary.try_borrow_mut()
        {
            apply_slice_and_chrome(&mut web, self.slice, self.chrome);
        }
    }

    fn embedded_chrome(&self) -> bool {
        self.chrome.suppress_native_menus()
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.chrome = if embedded {
            EmbeddedChrome::embedded()
        } else {
            EmbeddedChrome::standalone()
        };
        self.sync_primary();
        if let Some(primary) = &self.primary
            && let Ok(mut web) = primary.try_borrow_mut()
        {
            apply_slice_and_chrome(&mut web, self.slice, self.chrome);
        }
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        let Some(primary) = self.primary.clone().or_else(primary_app) else {
            return HitTestResult {
                engine_id: ENGINE_ID.to_string(),
                panel_slice: self.slice,
                bbox_norm: [query.x, query.y, query.width, query.height],
                hits: Vec::new(),
            };
        };
        let web = primary.borrow();
        hit_test_web_app(&web, self.slice, query)
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        let Some(primary) = self.primary.clone().or_else(primary_app) else {
            return ReadbackVerifiedReceipt {
                verb: verb.to_string(),
                engine_id: ENGINE_ID.to_string(),
                verified: false,
                failing_invariants: vec!["primary_app_not_mounted".to_string()],
                revision: 0,
                checksum_sha256: None,
            };
        };
        let web = primary.borrow();
        build_readback_receipt(&web, verb)
    }
}

fn boxes_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    let ax1 = a[0] + a[2].max(0.0);
    let ay1 = a[1] + a[3].max(0.0);
    let bx1 = b[0] + b[2].max(0.0);
    let by1 = b[1] + b[3].max(0.0);
    a[0] <= bx1 && ax1 >= b[0] && a[1] <= by1 && ay1 >= b[1]
}

fn collect_track_hits(
    tracks: &[filmcraft_project::Track],
    row_offset: usize,
    total_rows: f32,
    dur: f32,
    qbox: [f32; 4],
    hits: &mut Vec<HitTarget>,
) {
    for (idx, track) in tracks.iter().enumerate() {
        let row = (row_offset + idx) as f32;
        let y0 = (row / total_rows).clamp(0.0, 1.0);
        let h = (1.0 / total_rows).clamp(0.04, 1.0 - y0);
        let kind_str = match track.kind {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
        };
        if boxes_overlap([0.0, y0, 1.0, h], qbox) {
            hits.push(HitTarget {
                node_id: format!("track:{}", track.id.0),
                kind: format!("{kind_str}_layer"),
                label: track.name.clone(),
                bounds_norm: [0.0, y0, 1.0, h],
                metadata: json!({ "trackId": track.id.0, "kind": kind_str, "muted": track.muted, "locked": track.locked }),
            });
        }
        for clip in &track.items {
            let x0 = (clip.start.0.max(0) as f32 / dur).clamp(0.0, 1.0);
            let w = (clip.duration.0.max(1) as f32 / dur).clamp(0.01, 1.0 - x0);
            let bounds = [x0, y0, w, h];
            if boxes_overlap(bounds, qbox) {
                hits.push(HitTarget {
                    node_id: format!("clip:{}", clip.id.0),
                    kind: format!("{kind_str}_clip"),
                    label: clip.name.clone(),
                    bounds_norm: bounds,
                    metadata: json!({
                        "clipId": clip.id.0,
                        "trackId": track.id.0,
                        "startTicks": clip.start.0,
                        "durationTicks": clip.duration.0,
                        "enabled": clip.enabled,
                    }),
                });
            }
        }
    }
}

fn hit_test_web_app(web: &WebApp, slice: PanelSlice, query: &HitTestBox) -> HitTestResult {
    let qbox = [
        query.x.clamp(0.0, 1.0),
        query.y.clamp(0.0, 1.0),
        query.width.clamp(0.0, 1.0),
        query.height.clamp(0.0, 1.0),
    ];
    let mut hits = Vec::new();
    if let Some(seq_id) = web.app.session.state.active_sequence
        && let Some(seq) = web.app.session.project.sequence(seq_id)
    {
        let dur = seq.duration().0.max(1) as f32;
        let total_rows = (seq.video_tracks.len() + seq.audio_tracks.len() + seq.caption_tracks.len()).max(1) as f32;
        collect_track_hits(&seq.video_tracks, 0, total_rows, dur, qbox, &mut hits);
        collect_track_hits(&seq.audio_tracks, seq.video_tracks.len(), total_rows, dur, qbox, &mut hits);
        let cap_offset = seq.video_tracks.len() + seq.audio_tracks.len();
        for (idx, cap_track) in seq.caption_tracks.iter().enumerate() {
            let y0 = ((cap_offset + idx) as f32 / total_rows).clamp(0.0, 1.0);
            let h = (1.0 / total_rows).clamp(0.04, 1.0 - y0);
            if boxes_overlap([0.0, y0, 1.0, h], qbox) {
                hits.push(HitTarget {
                    node_id: format!("caption_track:{}", cap_track.id.0),
                    kind: "caption_layer".to_string(),
                    label: cap_track.name.clone(),
                    bounds_norm: [0.0, y0, 1.0, h],
                    metadata: json!({ "trackId": cap_track.id.0, "captions": cap_track.captions.len() }),
                });
            }
        }
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: slice,
        bbox_norm: qbox,
        hits,
    }
}

/// Builds a [`ReadbackVerifiedReceipt`] for the `BeforeStop` gate.
pub fn build_readback_receipt(web: &WebApp, verb: &str) -> ReadbackVerifiedReceipt {
    let mut failing = Vec::new();
    if let Some(seq_id) = web.app.session.state.active_sequence
        && let Some(seq) = web.app.session.project.sequence(seq_id)
        && let Err(err) = seq.check_bounds()
    {
        failing.push(format!("sequence_bounds_invalid: {err}"));
    }
    if let Some(audio) = &web.audio
        && audio.uses_injected_host()
        && audio.sample_rate() != AUDIO_HOST_SAMPLE_RATE_HZ
    {
        failing.push(format!("audio_sample_rate_mismatch: {}", audio.sample_rate()));
    }
    if REQUIRES_COOP_COEP {
        failing.push("coop_coep_must_be_false".to_string());
    }
    let revision = web.app.session.revision;
    let payload = format!(
        "{}|{}|{}|{}|{}",
        ENGINE_ID,
        revision,
        web.panel_slice.as_str(),
        web.app.session.is_dirty(),
        web.app.session.project.items.len()
    );
    ReadbackVerifiedReceipt {
        verb: if verb.trim().is_empty() { "before_stop".to_string() } else { verb.trim().to_string() },
        engine_id: ENGINE_ID.to_string(),
        verified: failing.is_empty(),
        failing_invariants: failing,
        revision,
        checksum_sha256: Some(sha256_hex(payload.as_bytes())),
    }
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w[..16].iter_mut().enumerate() {
            let off = i * 4;
            *word = u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

fn parse_hit_box(params: &Value, input_map: Option<&ViewportInputMap>) -> HitTestBox {
    if let Some(arr) = params.get("bbox").or_else(|| params.get("bbox_norm")).and_then(Value::as_array)
        && arr.len() >= 4
    {
        let x = arr[0].as_f64().unwrap_or(0.0) as f32;
        let y = arr[1].as_f64().unwrap_or(0.0) as f32;
        let w = arr[2].as_f64().unwrap_or(1.0) as f32;
        let h = arr[3].as_f64().unwrap_or(1.0) as f32;
        return HitTestBox {
            x,
            y,
            width: w,
            height: h,
            viewport_id: input_map.map(|m| m.viewport_id.clone()),
            panel_slice: input_map.map(|m| m.panel_slice),
        };
    }
    if let Some(map) = input_map
        && let (Some(x0), Some(y0)) = (params.get("xPx").and_then(Value::as_f64), params.get("yPx").and_then(Value::as_f64))
    {
        let x1 = params.get("x1Px").and_then(Value::as_f64).unwrap_or(x0 + 1.0);
        let y1 = params.get("y1Px").and_then(Value::as_f64).unwrap_or(y0 + 1.0);
        return map.hit_box_norm(x0 as f32, y0 as f32, x1 as f32, y1 as f32);
    }
    HitTestBox {
        x: params.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32,
        y: params.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32,
        width: params.get("width").and_then(Value::as_f64).unwrap_or(1.0) as f32,
        height: params.get("height").and_then(Value::as_f64).unwrap_or(1.0) as f32,
        viewport_id: input_map.map(|m| m.viewport_id.clone()),
        panel_slice: input_map.map(|m| m.panel_slice),
    }
}

pub fn rpc_hit_test(params: &Value) -> Value {
    let Some(primary) = primary_app() else {
        return json!({ "ok": false, "error": "primary app not mounted" });
    };
    let slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .map_or(PanelSlice::Full, normalize_slice);
    let q = parse_hit_box(params, None);
    let web = primary.borrow();
    let res = hit_test_web_app(&web, slice, &q);
    json!({ "ok": true, "result": res })
}

pub fn rpc_readback_receipt(params: &Value) -> Value {
    let Some(primary) = primary_app() else {
        return json!({ "ok": false, "error": "primary app not mounted" });
    };
    let verb = params.get("verb").and_then(Value::as_str).unwrap_or("before_stop");
    let web = primary.borrow();
    let receipt = build_readback_receipt(&web, verb);
    json!({ "ok": true, "result": receipt })
}

fn json_from_js(value: &JsValue) -> Value {
    if value.is_undefined() || value.is_null() {
        return json!({});
    }
    js_sys::JSON::stringify(value)
        .ok()
        .and_then(|s| s.as_string())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn js_from_json(value: &Value) -> JsValue {
    js_sys::JSON::parse(&value.to_string()).unwrap_or(JsValue::NULL)
}

fn parse_mount_options(opts: &JsValue) -> (MountOptions, Option<JsValue>) {
    let val = json_from_js(opts);
    let mut parsed = MountOptions::from_json(&val);
    parsed.engine_id = ENGINE_ID.to_string();
    parsed.panel_slice = normalize_slice(parsed.panel_slice);
    let audio_host = if opts.is_object() && !opts.is_null() {
        js_sys::Reflect::get(opts, &"audioHost".into())
            .ok()
            .filter(|v| !v.is_undefined() && !v.is_null())
    } else {
        None
    };
    (parsed, audio_host)
}

fn configure_canvas_attrs(canvas: &HtmlCanvasElement, rec: &MountHandleRecord) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", ENGINE_ID);
    let _ = canvas.set_attribute("data-iframe", "false");
    let _ = canvas.set_attribute("data-handle-id", &rec.handle_id);
    let _ = canvas.set_attribute("data-panel-slice", rec.panel_slice.as_str());
    let _ = canvas.set_attribute("data-embedded-chrome", if rec.embedded_chrome { "true" } else { "false" });
    let _ = canvas.set_attribute("data-wgpu-setup", "existing");
}

fn canvas_size_and_dpr(canvas: &HtmlCanvasElement, fallback_dpr: f32) -> (f32, f32, f32) {
    let rect = canvas.get_bounding_client_rect();
    let w = if rect.width() > 0.0 {
        rect.width() as f32
    } else {
        (canvas.client_width().max(canvas.width() as i32)).max(1) as f32
    };
    let h = if rect.height() > 0.0 {
        rect.height() as f32
    } else {
        (canvas.client_height().max(canvas.height() as i32)).max(1) as f32
    };
    let dpr = web_sys::window()
        .map(|win| win.device_pixel_ratio() as f32)
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(fallback_dpr);
    (w, h, dpr)
}

fn attach_viewport_listeners(canvas: &HtmlCanvasElement, handle_id: String) {
    let hid_focus = handle_id.clone();
    let on_focus = Closure::<dyn FnMut()>::new(move || {
        REGISTRY.with(|r| {
            r.borrow_mut().focus_viewport(&hid_focus);
        });
    });
    let _ = canvas.add_event_listener_with_callback("pointerdown", on_focus.as_ref().unchecked_ref());
    let _ = canvas.add_event_listener_with_callback("focus", on_focus.as_ref().unchecked_ref());
    on_focus.forget();
}

struct FilmSliceRunner {
    handle_id: String,
    view: Rc<RefCell<FilmSliceView>>,
    fonts_ready: bool,
}

impl eframe::App for FilmSliceRunner {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let (parked, disposed, primary) = {
            let v = self.view.borrow();
            (v.parked, v.disposed, v.primary.clone().or_else(primary_app))
        };
        if parked || disposed {
            return;
        }
        if let Some(primary) = primary
            && let Ok(mut web) = primary.try_borrow_mut()
        {
            eframe::App::raw_input_hook(&mut *web, ctx, raw_input);
        }
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let (parked, disposed, primary) = {
            let v = self.view.borrow();
            (v.parked, v.disposed, v.primary.clone().or_else(primary_app))
        };
        if parked || disposed || !is_active_logic_owner(&self.handle_id) {
            return;
        }
        if let Some(primary) = primary
            && let Ok(mut web) = primary.try_borrow_mut()
        {
            eframe::App::logic(&mut *web, ctx, frame);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let (parked, disposed, slice, chrome, primary) = {
            let v = self.view.borrow();
            (
                v.parked,
                v.disposed,
                v.slice,
                v.chrome,
                v.primary.clone().or_else(primary_app),
            )
        };
        if parked || disposed {
            return;
        }
        let ctx = ui.ctx().clone();
        if let Some(primary) = primary
            && let Ok(mut web) = primary.try_borrow_mut()
        {
            if !self.fonts_ready {
                self.fonts_ready = true;
                filmcraft_ui_egui::framework::install_headless(&ctx);
                filmcraft_ui_egui::install_ime_reset_callbacks(&ctx);
                filmcraft_ui_egui::theme::install(&ctx, &web.app.tokens);
            }
            web.render_slice(ui, frame, slice, chrome);
        }
    }
}

async fn start_slice_runner(
    view: &Rc<RefCell<FilmSliceView>>,
    canvas: HtmlCanvasElement,
) -> Result<(), JsValue> {
    let existing = ensure_existing_wgpu(&canvas)
        .await
        .map_err(|e| JsValue::from_str(&e))?;
    let mut web_options = eframe::WebOptions::default();
    web_options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);
    let runner = eframe::WebRunner::new();
    let view_for_app = Rc::clone(view);
    let handle_id = view.borrow().handle_id.clone();
    {
        let mut v = view.borrow_mut();
        v.canvas = Some(canvas.clone());
        v.parked = false;
        v.disposed = false;
        v.runner = Some(runner.clone());
    }
    runner
        .start(
            canvas,
            web_options,
            Box::new(move |cc| {
                view_for_app.borrow_mut().egui_ctx = Some(cc.egui_ctx.clone());
                Ok(Box::new(FilmSliceRunner {
                    handle_id,
                    view: view_for_app,
                    fonts_ready: false,
                }))
            }),
        )
        .await
}

fn lifecycle_str(state: MountLifecycleState) -> &'static str {
    match state {
        MountLifecycleState::Mounted => "mounted",
        MountLifecycleState::Parked => "parked",
        MountLifecycleState::Disposed => "disposed",
    }
}

fn sync_handle_props(obj: &js_sys::Object, handle_id: &str) {
    REGISTRY.with(|r| {
        if let Some(rec) = r.borrow().get(handle_id) {
            let _ = js_sys::Reflect::set(obj, &"panelSlice".into(), &rec.panel_slice.as_str().into());
            let _ = js_sys::Reflect::set(obj, &"state".into(), &lifecycle_str(rec.state).into());
        }
    });
}

fn install_async_method(
    obj: &js_sys::Object,
    name: &str,
    handler: impl Fn(JsValue, JsValue) -> js_sys::Promise + 'static,
) {
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> js_sys::Promise>::new(handler);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref().unchecked_ref());
    cb.forget();
}

fn install_sync_method(
    obj: &js_sys::Object,
    name: &str,
    handler: impl Fn(JsValue, JsValue, JsValue) -> JsValue + 'static,
) {
    let cb = Closure::<dyn FnMut(JsValue, JsValue, JsValue) -> JsValue>::new(handler);
    let _ = js_sys::Reflect::set(obj, &name.into(), cb.as_ref().unchecked_ref());
    cb.forget();
}

fn build_js_mount_handle(
    rec: &MountHandleRecord,
    view: Rc<RefCell<FilmSliceView>>,
) -> js_sys::Object {
    let handle = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&handle, &"handleId".into(), &rec.handle_id.as_str().into());
    let _ = js_sys::Reflect::set(&handle, &"engineId".into(), &ENGINE_ID.into());
    let _ = js_sys::Reflect::set(&handle, &"panelSlice".into(), &rec.panel_slice.as_str().into());
    let _ = js_sys::Reflect::set(&handle, &"state".into(), &lifecycle_str(rec.state).into());
    let _ = js_sys::Reflect::set(&handle, &"viewportId".into(), &rec.input_map.viewport_id.as_str().into());
    let _ = js_sys::Reflect::set(&handle, &"embeddedChrome".into(), &rec.embedded_chrome.into());
    let _ = js_sys::Reflect::set(&handle, &"wgpuSetup".into(), &"existing".into());
    let _ = js_sys::Reflect::set(&handle, &"requiresCoopCoep".into(), &REQUIRES_COOP_COEP.into());

    let hid_park = rec.handle_id.clone();
    let h_park = handle.clone();
    let v_park = Rc::clone(&view);
    install_async_method(&handle, "park", move |_, _| {
        REGISTRY.with(|r| {
            r.borrow_mut().park(&hid_park);
        });
        let runner = {
            let mut v = v_park.borrow_mut();
            v.parked = true;
            v.runner.take()
        };
        if let Some(r) = runner {
            r.destroy();
        }
        LOGIC_OWNER_HANDLE.with(|cell| {
            let mut owner = cell.borrow_mut();
            if owner.as_deref() == Some(&hid_park) {
                *owner = None;
            }
        });
        sync_handle_props(&h_park, &hid_park);
        js_sys::Promise::resolve(&JsValue::UNDEFINED)
    });

    let hid_resume = rec.handle_id.clone();
    let h_resume = handle.clone();
    let v_resume = Rc::clone(&view);
    install_async_method(&handle, "resume", move |canvas_arg, _| {
        let hid_c = hid_resume.clone();
        let h_c = h_resume.clone();
        let v_c = Rc::clone(&v_resume);
        wasm_bindgen_futures::future_to_promise(async move {
            let target_canvas = canvas_arg
                .dyn_into::<HtmlCanvasElement>()
                .ok()
                .or_else(|| v_c.borrow().canvas.clone())
                .ok_or_else(|| JsValue::from_str("missing canvas for resume"))?;
            REGISTRY.with(|r| {
                r.borrow_mut().resume(&hid_c);
            });
            start_slice_runner(&v_c, target_canvas).await?;
            sync_handle_props(&h_c, &hid_c);
            Ok(JsValue::UNDEFINED)
        })
    });

    let hid_resize = rec.handle_id.clone();
    let v_resize = Rc::clone(&view);
    install_sync_method(&handle, "resize", move |w_js, h_js, dpr_js| {
        let w = w_js.as_f64().unwrap_or(0.0) as f32;
        let h = h_js.as_f64().unwrap_or(0.0) as f32;
        let dpr = dpr_js.as_f64().unwrap_or(1.0) as f32;
        REGISTRY.with(|r| {
            r.borrow_mut().resize(&hid_resize, w, h, dpr);
        });
        let vb = v_resize.borrow();
        if let Some(c) = &vb.canvas {
            c.set_width((w.max(1.0) * dpr.max(1.0)) as u32);
            c.set_height((h.max(1.0) * dpr.max(1.0)) as u32);
        }
        if let Some(ctx) = &vb.egui_ctx {
            ctx.request_repaint();
        }
        JsValue::UNDEFINED
    });

    let hid_slice = rec.handle_id.clone();
    let h_slice = handle.clone();
    let v_slice = Rc::clone(&view);
    install_sync_method(&handle, "setPanelSlice", move |slice_js, _, _| {
        let raw = slice_js.as_string().unwrap_or_default();
        if let Some(parsed) = PanelSlice::parse(&raw) {
            let norm = normalize_slice(parsed);
            REGISTRY.with(|r| {
                r.borrow_mut().set_panel_slice(&hid_slice, norm);
            });
            v_slice.borrow_mut().set_panel_slice(norm);
            let vb = v_slice.borrow();
            if let Some(c) = &vb.canvas {
                let _ = c.set_attribute("data-panel-slice", norm.as_str());
            }
            if let Some(ctx) = &vb.egui_ctx {
                ctx.request_repaint();
            }
            sync_handle_props(&h_slice, &hid_slice);
        }
        JsValue::UNDEFINED
    });

    install_async_method(&handle, "execute", move |cmd_js, params_js| {
        let cmd = cmd_js.as_string().unwrap_or_default();
        let params = json_from_js(&params_js);
        let Some(host) = primary_host() else {
            return js_sys::Promise::reject(&JsValue::from_str("primary host not mounted"));
        };
        wasm_bindgen_futures::future_to_promise(async move {
            let res = host_bridge::dispatch_rpc_request(
                host,
                "engine.execute".to_string(),
                json!({ "command": cmd, "params": params }),
            )
            .await;
            Ok(js_from_json(&res))
        })
    });

    let hid_rpc = rec.handle_id.clone();
    let v_rpc = Rc::clone(&view);
    install_async_method(&handle, "rpc", move |method_js, params_js| {
        let method = method_js.as_string().unwrap_or_default();
        let params = json_from_js(&params_js);
        if method == "selection.hitTest" {
            let input_map = REGISTRY.with(|r| r.borrow().get(&hid_rpc).map(|rec| rec.input_map.clone()));
            let query = parse_hit_box(&params, input_map.as_ref());
            let res = v_rpc.borrow().hit_test(&query);
            return js_sys::Promise::resolve(&js_from_json(&json!({ "ok": true, "result": res })));
        }
        if method == "beforeStop.readbackReceipt" {
            let verb = params.get("verb").and_then(Value::as_str).unwrap_or("before_stop");
            let receipt = v_rpc.borrow().readback_receipt(verb);
            return js_sys::Promise::resolve(&js_from_json(&json!({ "ok": true, "result": receipt })));
        }
        let Some(host) = primary_host() else {
            return js_sys::Promise::reject(&JsValue::from_str("primary host not mounted"));
        };
        wasm_bindgen_futures::future_to_promise(async move {
            let res = host_bridge::dispatch_rpc_request(host, method, params).await;
            Ok(js_from_json(&res))
        })
    });

    let hid_dispose = rec.handle_id.clone();
    let h_dispose = handle.clone();
    let v_dispose = Rc::clone(&view);
    install_async_method(&handle, "dispose", move |_, _| {
        REGISTRY.with(|r| {
            r.borrow_mut().dispose(&hid_dispose);
        });
        let runner = {
            let mut v = v_dispose.borrow_mut();
            v.disposed = true;
            v.parked = true;
            v.canvas = None;
            v.runner.take()
        };
        if let Some(r) = runner {
            r.destroy();
        }
        LOGIC_OWNER_HANDLE.with(|cell| {
            let mut owner = cell.borrow_mut();
            if owner.as_deref() == Some(&hid_dispose) {
                *owner = None;
            }
        });
        sync_handle_props(&h_dispose, &hid_dispose);
        js_sys::Promise::resolve(&JsValue::UNDEFINED)
    });

    let hid_map = rec.handle_id.clone();
    install_sync_method(&handle, "mapPointer", move |x_js, y_js, _| {
        let x = x_js.as_f64().unwrap_or(0.0) as f32;
        let y = y_js.as_f64().unwrap_or(0.0) as f32;
        let (mx, my) = REGISTRY.with(|r| {
            r.borrow()
                .get(&hid_map)
                .map_or((x, y), |rec| rec.input_map.map_pointer(x, y))
        });
        js_from_json(&json!({ "x": mx, "y": my }))
    });

    handle
}

/// Public wasm-bindgen multi-mount entrypoint: mounts the primary `Rc<RefCell<WebApp>>` once
/// (enforcing `WgpuSetup::Existing`, zero `COOP/COEP`, and `48 kHz` `@fogbreak/audio-host`),
/// and mounts unlimited concurrent `SliceApp` `panelSlice` views sharing that single primary.
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    wasm_bindgen_futures::future_to_promise(async move {
        let (mount_opts, audio_host) = parse_mount_options(&opts);
        let rec = REGISTRY.with(|r| r.borrow_mut().mount(&mount_opts));
        let (w, h, dpr) = canvas_size_and_dpr(&canvas, mount_opts.device_pixel_ratio);
        REGISTRY.with(|r| {
            r.borrow_mut().resize(&rec.handle_id, w, h, dpr);
        });
        configure_canvas_attrs(&canvas, &rec);
        attach_viewport_listeners(&canvas, rec.handle_id.clone());

        let chrome = if mount_opts.embedded_chrome {
            EmbeddedChrome::embedded()
        } else {
            EmbeddedChrome::standalone()
        };

        let (primary_runner, primary_ctx) = if primary_app().is_none() {
            PRIMARY_HANDLE_ID.with(|cell| *cell.borrow_mut() = Some(rec.handle_id.clone()));
            LOGIC_OWNER_HANDLE.with(|cell| *cell.borrow_mut() = Some(rec.handle_id.clone()));
            let (runner, ctx) = crate::web::start_primary_mount(canvas.clone(), mount_opts, chrome, audio_host).await?;
            (Some(runner), ctx)
        } else {
            (None, None)
        };

        let view = Rc::new(RefCell::new(FilmSliceView {
            handle_id: rec.handle_id.clone(),
            slice: rec.panel_slice,
            chrome,
            canvas: Some(canvas.clone()),
            primary: primary_app(),
            runner: primary_runner,
            egui_ctx: primary_ctx,
            parked: false,
            disposed: false,
        }));
        if PRIMARY_HANDLE_ID.with(|p| p.borrow().as_deref() != Some(&rec.handle_id)) {
            start_slice_runner(&view, canvas.clone()).await?;
        }
        SLICE_VIEWS.with(|list| list.borrow_mut().push(Rc::clone(&view)));
        Ok(build_js_mount_handle(&rec, view).into())
    })
}
