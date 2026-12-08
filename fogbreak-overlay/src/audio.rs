//! Audio output routing for Fogbreak Film.
//!
//! Routes playback through the injected `48 kHz` `@fogbreak/audio-host` handle when present
//! (never constructing a rogue `AudioContext`), and only falls back to a local WebAudio context
//! in standalone builds with no injected host. All audio UI labels use `"Audio Booth"`.

use std::cell::RefCell;
use std::rc::Rc;

use filmcraft_ui_egui::{AudioDevices, AudioOut};
use fogbreak_craft_mount::{AUDIO_BOOTH_LABEL, AUDIO_HOST_SAMPLE_RATE_HZ};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

/// Seconds of audio kept queued ahead of the output.
const AHEAD_S: f64 = 0.25;
/// Frames per posted block.
const BLOCK: usize = 2048;

enum Backend {
    InjectedHost {
        host: Option<js_sys::Object>,
        host_id: Option<String>,
        sample_rate_hz: u32,
        started_at_ms: f64,
    },
    StandaloneWorklet {
        ctx: web_sys::AudioContext,
        node: Option<web_sys::AudioWorkletNode>,
        played: u64,
        played_at: f64,
        reported: bool,
    },
}

struct State {
    backend: Backend,
    fill: Option<Box<dyn FnMut(&mut [f32], usize) + Send>>,
    generation: u32,
    queued: u64,
}

/// Shared handle: one is the app's [`AudioOut`], one is pumped by the host every frame.
#[derive(Clone)]
pub struct Handle(Rc<RefCell<State>>);

fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map_or(0.0, |p| p.now())
}

fn global_injected_audio_host() -> Option<js_sys::Object> {
    let global = js_sys::global();
    for key in ["__FOGBREAK_AUDIO_HOST__", "fogbreakAudioHost"] {
        if let Ok(val) = js_sys::Reflect::get(&global, &JsValue::from_str(key))
            && val.is_object()
            && !val.is_null()
            && let Ok(obj) = val.dyn_into::<js_sys::Object>()
        {
            return Some(obj);
        }
    }
    None
}

fn resolve_sample_rate(host: Option<&js_sys::Object>, requested_hz: u32) -> u32 {
    if let Some(obj) = host
        && let Ok(val) = js_sys::Reflect::get(obj, &JsValue::from_str("sampleRateHz"))
        && let Some(n) = val.as_f64()
        && n.is_finite()
        && n > 0.0
    {
        return n as u32;
    }
    if requested_hz > 0 {
        requested_hz
    } else {
        AUDIO_HOST_SAMPLE_RATE_HZ
    }
}

fn call_host_zero(obj: &js_sys::Object, method: &str) {
    if let Ok(prop) = js_sys::Reflect::get(obj, &JsValue::from_str(method))
        && let Some(func) = prop.dyn_ref::<js_sys::Function>()
    {
        let _ = func.call0(obj);
    }
}

fn call_host_samples(obj: &js_sys::Object, samples: &js_sys::Float32Array, rate_hz: u32) {
    for method in ["pushAudio", "postSamples", "writeFrames"] {
        if let Ok(prop) = js_sys::Reflect::get(obj, &JsValue::from_str(method))
            && let Some(func) = prop.dyn_ref::<js_sys::Function>()
        {
            let _ = func.call2(obj, samples, &JsValue::from_f64(f64::from(rate_hz)));
            return;
        }
    }
}

fn host_played_frames(obj: &js_sys::Object) -> Option<u64> {
    let prop = js_sys::Reflect::get(obj, &JsValue::from_str("playedFrames")).ok()?;
    let func = prop.dyn_ref::<js_sys::Function>()?;
    let val = func.call0(obj).ok()?;
    let n = val.as_f64()?;
    if n.is_finite() && n >= 0.0 {
        Some(n as u64)
    } else {
        None
    }
}

impl Handle {
    /// Creates an audio handle routing through an injected `@fogbreak/audio-host` if present,
    /// otherwise creating a single standalone `48 kHz` WebAudio context.
    pub fn new() -> Option<Self> {
        Self::new_with_host(None, None, AUDIO_HOST_SAMPLE_RATE_HZ)
    }

    /// Creates an audio handle with optional injected `@fogbreak/audio-host` handle or id.
    /// Never creates a rogue `AudioContext` when an `@fogbreak/audio-host` handle/id is injected.
    pub fn new_with_host(
        audio_host_id: Option<String>,
        audio_host: Option<JsValue>,
        requested_rate_hz: u32,
    ) -> Option<Self> {
        let explicit_host = audio_host
            .filter(|v| v.is_object() && !v.is_null())
            .and_then(|v| v.dyn_into::<js_sys::Object>().ok())
            .or_else(global_injected_audio_host);

        if explicit_host.is_some() || audio_host_id.is_some() {
            let sample_rate_hz = resolve_sample_rate(explicit_host.as_ref(), requested_rate_hz);
            crate::set_info("audioHost", serde_json::json!(AUDIO_BOOTH_LABEL));
            crate::set_info("audioSampleRateHz", serde_json::json!(sample_rate_hz));
            return Some(Self(Rc::new(RefCell::new(State {
                backend: Backend::InjectedHost {
                    host: explicit_host,
                    host_id: audio_host_id,
                    sample_rate_hz,
                    started_at_ms: 0.0,
                },
                fill: None,
                generation: 0,
                queued: 0,
            }))));
        }

        Self::new_standalone_fallback()
    }

    fn new_standalone_fallback() -> Option<Self> {
        let opts = web_sys::AudioContextOptions::new();
        opts.set_latency_hint(&"interactive".into());
        opts.set_sample_rate(AUDIO_HOST_SAMPLE_RATE_HZ as f32);
        let ctx = web_sys::AudioContext::new_with_context_options(&opts).ok()?;
        let h = Self(Rc::new(RefCell::new(State {
            backend: Backend::StandaloneWorklet {
                ctx: ctx.clone(),
                node: None,
                played: 0,
                played_at: 0.0,
                reported: false,
            },
            fill: None,
            generation: 0,
            queued: 0,
        })));
        Self::init_worklet(&h, ctx);
        Some(h)
    }

    fn init_worklet(h: &Self, ctx: web_sys::AudioContext) {
        let weak = Rc::downgrade(&h.0);
        let ctx_worklet = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let loaded = load_worklet_node(&ctx_worklet).await;
            let Some(st) = weak.upgrade() else { return };
            match loaded {
                Ok(node) => {
                    attach_worklet_listener(&st, &node);
                    if let Backend::StandaloneWorklet { node: slot, .. } = &mut st.borrow_mut().backend {
                        *slot = Some(node);
                    }
                    crate::set_info("audioWorklet", serde_json::json!(true));
                }
                Err(e) => {
                    log::warn!("Audio Booth worklet unavailable: {e:?}");
                    crate::set_info("audioWorklet", serde_json::json!(false));
                }
            }
        });
        install_gesture_resume(&ctx);
    }

    fn post(node: &web_sys::AudioWorkletNode, msg: &JsValue, transfer: Option<&JsValue>) {
        if let Ok(port) = node.port() {
            let _ = match transfer {
                Some(t) => port.post_message_with_transferable(msg, &js_sys::Array::of1(t)),
                None => port.post_message(msg),
            };
        }
    }

    fn estimate(s: &State) -> u64 {
        match &s.backend {
            Backend::InjectedHost {
                host,
                sample_rate_hz,
                started_at_ms,
                ..
            } => {
                if let Some(obj) = host
                    && let Some(frames) = host_played_frames(obj)
                {
                    return frames.min(s.queued);
                }
                let elapsed_s = ((now_ms() - *started_at_ms).max(0.0)) / 1000.0;
                ((elapsed_s * f64::from(*sample_rate_hz)) as u64).min(s.queued)
            }
            Backend::StandaloneWorklet {
                ctx,
                played,
                played_at,
                reported,
                ..
            } => {
                if !*reported {
                    return 0;
                }
                let sr = f64::from(ctx.sample_rate());
                let ahead = ((ctx.current_time() - *played_at).max(0.0) * sr) as u64;
                (*played + ahead).min(s.queued)
            }
        }
    }

    /// Mix and post audio until [`AHEAD_S`] is queued (called every frame).
    pub fn pump(&self) {
        let mut s = self.0.borrow_mut();
        if s.fill.is_none() {
            return;
        }
        let sample_rate = match &s.backend {
            Backend::InjectedHost { sample_rate_hz, .. } => f64::from(*sample_rate_hz),
            Backend::StandaloneWorklet { ctx, node, .. } => {
                if node.is_none() {
                    return;
                }
                f64::from(ctx.sample_rate())
            }
        };
        let target = (AHEAD_S * sample_rate) as u64;
        let mut guard = 0;
        while s.queued.saturating_sub(Self::estimate(&s)) < target && guard < 16 {
            guard += 1;
            let mut buf = vec![0f32; BLOCK * 2];
            if let Some(f) = s.fill.as_mut() {
                f(&mut buf, 2);
            }
            let arr = js_sys::Float32Array::from(&buf[..]);
            let generation = s.generation;
            match &s.backend {
                Backend::InjectedHost {
                    host,
                    sample_rate_hz,
                    ..
                } => {
                    if let Some(obj) = host {
                        call_host_samples(obj, &arr, *sample_rate_hz);
                    }
                }
                Backend::StandaloneWorklet { node, .. } => {
                    if let Some(n) = node {
                        let msg = js_sys::Object::new();
                        let _ = js_sys::Reflect::set(&msg, &"type".into(), &"data".into());
                        let _ = js_sys::Reflect::set(&msg, &"gen".into(), &generation.into());
                        let _ = js_sys::Reflect::set(&msg, &"samples".into(), &arr);
                        Self::post(n, &msg, Some(&arr.buffer()));
                    }
                }
            }
            s.queued += BLOCK as u64;
        }
    }

    fn reset(s: &mut State) {
        s.generation = s.generation.wrapping_add(1);
        s.queued = 0;
        let generation = s.generation;
        match &mut s.backend {
            Backend::InjectedHost {
                host,
                started_at_ms,
                ..
            } => {
                *started_at_ms = now_ms();
                if let Some(obj) = host {
                    call_host_zero(obj, "reset");
                }
            }
            Backend::StandaloneWorklet {
                node,
                played,
                reported,
                ..
            } => {
                *played = 0;
                *reported = false;
                if let Some(n) = node {
                    let msg = js_sys::Object::new();
                    let _ = js_sys::Reflect::set(&msg, &"type".into(), &"reset".into());
                    let _ = js_sys::Reflect::set(&msg, &"gen".into(), &generation.into());
                    Self::post(n, &msg, None);
                }
            }
        }
    }

    /// Returns whether this handle is bound to an injected `@fogbreak/audio-host` (no local `AudioContext`).
    pub fn uses_injected_host(&self) -> bool {
        matches!(self.0.borrow().backend, Backend::InjectedHost { .. })
    }

    /// Returns the injected host identifier if configured.
    pub fn injected_host_id(&self) -> Option<String> {
        match &self.0.borrow().backend {
            Backend::InjectedHost { host_id, .. } => host_id.clone(),
            Backend::StandaloneWorklet { .. } => None,
        }
    }
}

async fn load_worklet_node(ctx: &web_sys::AudioContext) -> Result<web_sys::AudioWorkletNode, JsValue> {
    let worklet = ctx.audio_worklet()?;
    JsFuture::from(worklet.add_module("audio-worklet.js")?).await?;
    let opts = web_sys::AudioWorkletNodeOptions::new();
    opts.set_number_of_inputs(0);
    opts.set_number_of_outputs(1);
    opts.set_output_channel_count(&js_sys::Array::of1(&2.into()));
    let node = web_sys::AudioWorkletNode::new_with_options(ctx, "fogbreak-film-output", &opts)?;
    node.connect_with_audio_node(&ctx.destination())?;
    Ok(node)
}

fn attach_worklet_listener(st: &Rc<RefCell<State>>, node: &web_sys::AudioWorkletNode) {
    let w = Rc::downgrade(st);
    let on_msg = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |e: web_sys::MessageEvent| {
        let Some(st) = w.upgrade() else { return };
        let d = e.data();
        let num = |k: &str| {
            js_sys::Reflect::get(&d, &k.into())
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
        };
        let mut s = st.borrow_mut();
        let generation = s.generation;
        if num("gen") as u32 == generation
            && let Backend::StandaloneWorklet {
                played,
                played_at,
                reported,
                ..
            } = &mut s.backend
        {
            *played = num("played") as u64;
            *played_at = num("time");
            *reported = true;
        }
    });
    if let Ok(port) = node.port() {
        port.set_onmessage(Some(on_msg.as_ref().unchecked_ref()));
    }
    on_msg.forget();
}

fn install_gesture_resume(ctx: &web_sys::AudioContext) {
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        let c = ctx.clone();
        let resume = Closure::<dyn FnMut()>::new(move || {
            if c.state() != web_sys::AudioContextState::Running {
                let _ = c.resume();
            }
        });
        for ev in ["pointerdown", "keydown"] {
            let _ = doc.add_event_listener_with_callback_and_bool(
                ev,
                resume.as_ref().unchecked_ref(),
                true,
            );
        }
        resume.forget();
    }
}

impl AudioOut for Handle {
    fn start(&mut self, fill: Box<dyn FnMut(&mut [f32], usize) + Send>) -> Result<u32, String> {
        {
            let mut s = self.0.borrow_mut();
            match &s.backend {
                Backend::InjectedHost { host, .. } => {
                    if let Some(obj) = host {
                        call_host_zero(obj, "resume");
                    }
                }
                Backend::StandaloneWorklet { ctx, node, .. } => {
                    if node.is_none() {
                        return Err("Audio Booth worklet not loaded".into());
                    }
                    if ctx.state() != web_sys::AudioContextState::Running {
                        let _ = ctx.resume();
                        return Err("Audio Booth suspended (no user gesture yet)".into());
                    }
                }
            }
            Self::reset(&mut s);
            s.fill = Some(fill);
        }
        self.pump();
        Ok(self.sample_rate())
    }

    fn stop(&mut self) {
        let mut s = self.0.borrow_mut();
        s.fill = None;
        if let Backend::InjectedHost { host: Some(obj), .. } = &s.backend {
            call_host_zero(obj, "suspend");
        }
        Self::reset(&mut s);
    }

    fn sample_rate(&self) -> u32 {
        match &self.0.borrow().backend {
            Backend::InjectedHost { sample_rate_hz, .. } => *sample_rate_hz,
            Backend::StandaloneWorklet { ctx, .. } => ctx.sample_rate() as u32,
        }
    }

    fn played_frames(&self) -> Option<u64> {
        let s = self.0.borrow();
        s.fill.as_ref().map(|_| Self::estimate(&s))
    }

    fn devices(&self) -> AudioDevices {
        AudioDevices {
            hosts: vec![AUDIO_BOOTH_LABEL.to_string()],
            inputs: Vec::new(),
            outputs: vec![AUDIO_BOOTH_LABEL.to_string()],
            output_channels: 2,
        }
    }
}
