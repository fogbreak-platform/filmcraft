//! Fogbreak Film in the browser (wasm32): `<canvas data-host="page">` host over full `FilmcraftApp`.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

#[cfg(target_arch = "wasm32")]
pub mod audio;
#[cfg(target_arch = "wasm32")]
pub mod download_pacing;
#[cfg(target_arch = "wasm32")]
pub mod fs;
#[cfg(target_arch = "wasm32")]
pub mod host_bridge;
#[cfg(target_arch = "wasm32")]
pub mod import;
#[cfg(target_arch = "wasm32")]
pub mod mount;
#[cfg(target_arch = "wasm32")]
pub mod opfs;
#[cfg(target_arch = "wasm32")]
pub mod recovery;
#[cfg(target_arch = "wasm32")]
pub mod recovery_policy;
pub mod theme;
#[cfg(target_arch = "wasm32")]
pub mod webcodecs;

#[cfg(target_arch = "wasm32")]
pub use mount::mount_canvas;

#[cfg(target_arch = "wasm32")]
mod web {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use filmcraft_engine::Session;
    use filmcraft_ui_egui::{FilmcraftApp, ThemeKind};
    use fogbreak_craft_mount::{MountOptions, PanelSlice};
    use fogbreak_craft_theme::EmbeddedChrome;
    use serde_json::{Value, json};
    use wasm_bindgen::JsValue;

    use crate::{audio, fs, host_bridge, import, mount, opfs, recovery, theme, webcodecs};

    pub type Action = Box<dyn FnOnce(&mut WebApp, &egui::Context)>;

    thread_local! {
        static ACTIONS: RefCell<Vec<Action>> = const { RefCell::new(Vec::new()) };
        static CTX: RefCell<Option<egui::Context>> = const { RefCell::new(None) };
        static INFO: RefCell<Value> = const { RefCell::new(Value::Null) };
    }

    pub fn post(f: impl FnOnce(&mut WebApp, &egui::Context) + 'static) {
        ACTIONS.with(|a| a.borrow_mut().push(Box::new(f)));
        repaint();
    }

    pub fn repaint() {
        CTX.with(|c| {
            if let Some(c) = c.borrow().as_ref() {
                c.request_repaint();
            }
        });
    }

    pub fn set_context(ctx: egui::Context) {
        CTX.with(|c| *c.borrow_mut() = Some(ctx));
    }

    pub fn set_info(key: &str, v: Value) {
        INFO.with(|i| {
            let mut i = i.borrow_mut();
            if !i.is_object() {
                *i = json!({});
            }
            i[key] = v;
        });
    }

    pub fn info() -> Value {
        INFO.with(|i| i.borrow().clone())
    }

    pub struct WebApp {
        pub app: FilmcraftApp,
        pub audio: Option<audio::Handle>,
        pub autosave: recovery::Autosave,
        pub chrome: EmbeddedChrome,
        pub panel_slice: PanelSlice,
        canvas: web_sys::HtmlCanvasElement,
        actions: host_bridge::ActionQueue,
        written: Arc<Mutex<Vec<String>>>,
        last_dirty: Option<bool>,
        dark_state: Arc<Mutex<bool>>,
    }

    struct RunnerApp(Rc<RefCell<WebApp>>);

    impl eframe::App for RunnerApp {
        fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
            if let Ok(mut w) = self.0.try_borrow_mut() {
                w.raw_input_hook(ctx, raw_input);
            }
        }

        fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
            if mount::is_active_primary_owner()
                && let Ok(mut w) = self.0.try_borrow_mut()
            {
                w.logic(ctx, frame);
            }
        }

        fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
            if let Ok(mut w) = self.0.try_borrow_mut() {
                let (slice, chrome) = mount::primary_slice_and_chrome()
                    .unwrap_or((w.panel_slice, w.chrome));
                w.render_slice(ui, frame, slice, chrome);
            }
        }
    }

    impl eframe::App for WebApp {
        fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
            self.app.raw_input_hook(ctx, raw_input);
        }

        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            let queued = ACTIONS.with(|a| std::mem::take(&mut *a.borrow_mut()));
            for f in queued {
                f(self, ctx);
            }
            host_bridge::process_actions(
                &mut self.app,
                ctx,
                &self.canvas,
                &self.actions,
                &self.dark_state,
            );
            self.app.logic_inner(ctx);
            let dark = *self.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            theme::apply_palette(ctx, dark);
            if self.app.session.pump_jobs(std::time::Duration::from_millis(30)) {
                ctx.request_repaint();
            }
            self.flush_saves();
            host_bridge::emit_dirty(
                &self.canvas,
                self.app.session.is_dirty(),
                &mut self.last_dirty,
            );
            if let Some(a) = &self.audio {
                a.pump();
            }
            self.autosave.tick(&self.app.session, ctx);
            self.app.finish_ime_reset_logic(ctx);
            filmcraft_ui_egui::framework::close_path(ctx, &mut self.app);
        }

        fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
            let dark = *self.dark_state.lock().unwrap_or_else(|e| e.into_inner());
            theme::apply_palette(ui.ctx(), dark);
            self.app.ui(ui, frame);
        }
    }

    impl WebApp {
        pub fn dark(&self) -> bool {
            *self.dark_state.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub fn render_slice(
            &mut self,
            ui: &mut egui::Ui,
            frame: &mut eframe::Frame,
            slice: PanelSlice,
            chrome: EmbeddedChrome,
        ) {
            let suppress = chrome.suppress_native_menus();
            self.app.ui.show_menu_bar = !suppress;
            self.app.ui.show_header = chrome.show_title_bar;
            self.app.ui.show_status_bar = chrome.show_status_bar;
            let dark = self.dark();
            theme::apply_palette(ui.ctx(), dark);
            if let Some(pk) = mount::panel_kind_for_slice(slice) {
                let bg = if dark {
                    theme::MONTEREY_SHALE
                } else {
                    theme::CARMEL_STONE
                };
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(bg))
                    .show(ui, |ui| {
                        let rect = ui.max_rect();
                        filmcraft_ui_egui::panels::show(&mut self.app, ui, pk, rect);
                    });
            } else {
                self.app.ui.keys.maximized = None;
                eframe::App::ui(&mut self.app, ui, frame);
            }
        }

        fn flush_saves(&self) {
            let paths =
                std::mem::take(&mut *self.written.lock().unwrap_or_else(|e| e.into_inner()));
            for path in paths {
                let Some(bytes) = fs::mem_bytes(&path) else { continue };
                let name = path.rsplit('/').next().unwrap_or(&path);
                let save_as = self.app.session.path.as_deref() != Some(path.as_str());
                host_bridge::deliver_save(&self.canvas, name, save_as, &bytes);
            }
        }
    }

    fn query_flag(name: &str) -> bool {
        web_sys::window()
            .and_then(|w| w.location().search().ok())
            .and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok())
            .is_some_and(|p| p.has(name))
    }

    fn init_session(
        recovered: Option<(String, Vec<u8>)>,
        demo: bool,
    ) -> (Session, Option<String>) {
        let mut session = Session::new(Arc::new(fs::WebServices));
        if let Some((name, bytes)) = recovered {
            let path = format!("/recovered/{name}");
            fs::put(&path, bytes);
            if session.execute("file.open", json!({ "path": path })).is_ok() {
                session.saved_revision = 0;
                return (session, Some(format!("Recovered unsaved changes to {name}")));
            }
        } else if demo {
            let _ = session.execute("file.openDemoProject", json!({}));
        }
        (session, None)
    }

    struct ShellInit {
        canvas: web_sys::HtmlCanvasElement,
        mount_opts: MountOptions,
        chrome: EmbeddedChrome,
        recovered: Option<(String, Vec<u8>)>,
        restored: usize,
        demo: bool,
        audio_host: Option<JsValue>,
    }

    fn build_shell(cc: &eframe::CreationContext<'_>, init: ShellInit) -> Rc<RefCell<WebApp>> {
        filmcraft_ui_egui::framework::install_headless(&cc.egui_ctx);
        filmcraft_ui_egui::install_ime_reset_callbacks(&cc.egui_ctx);
        set_context(cc.egui_ctx.clone());
        let wake_ctx = cc.egui_ctx.clone();
        fs::set_on_data(move || wake_ctx.request_repaint());

        let written = Arc::new(Mutex::new(Vec::new()));
        let written_hook = written.clone();
        fs::set_on_write(move |path, _| {
            written_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(path.to_string());
            repaint();
        });

        webcodecs::install();
        let (session, toast) = init_session(init.recovered, init.demo);
        let mut app = FilmcraftApp::new(session);
        import::install_hooks(&mut app);
        app.hooks.system_languages = Some(Box::new(|| {
            web_sys::window()
                .map(|w| {
                    w.navigator()
                        .languages()
                        .iter()
                        .filter_map(|v| v.as_string())
                        .collect()
                })
                .unwrap_or_default()
        }));
        let dark = init.mount_opts.dark;
        app.set_theme(&cc.egui_ctx, if dark { ThemeKind::Dark } else { ThemeKind::Light });
        theme::apply_palette(&cc.egui_ctx, dark);

        let (tx, rx) = std::sync::mpsc::channel();
        app = app.with_control(rx);
        if let Some(t) = toast {
            app.status(t);
        }
        let backend = cc
            .wgpu_render_state
            .as_ref()
            .map(|rs| rs.adapter.get_info().backend);
        if let Some(rs) = cc.wgpu_render_state.clone()
            && backend == Some(eframe::wgpu::Backend::BrowserWebGpu)
            && !query_flag("cpu")
        {
            app.set_wgpu(rs);
        }
        let audio = audio::Handle::new_with_host(
            init.mount_opts.audio_host_id.clone(),
            init.audio_host,
            init.mount_opts.audio_sample_rate_hz,
        );
        if let Some(a) = &audio {
            app.audio = Some(Box::new(a.clone()));
        }
        set_info("restoredMedia", json!(init.restored));

        let actions = host_bridge::ActionQueue::default();
        let dark_state = Arc::new(Mutex::new(dark));
        let host_ctx = host_bridge::HostContext {
            canvas: init.canvas.clone(),
            ctx: cc.egui_ctx.clone(),
            requests: tx,
            actions: actions.clone(),
            dark_state: dark_state.clone(),
        };
        host_bridge::listen_open_and_theme(&host_ctx);
        host_bridge::install_host_rpc(&host_ctx);
        host_bridge::emit_ready(&init.canvas);

        let mut web_app = WebApp {
            app,
            audio,
            autosave: recovery::Autosave::default(),
            chrome: init.chrome,
            panel_slice: init.mount_opts.panel_slice,
            canvas: init.canvas,
            actions,
            written,
            last_dirty: None,
            dark_state,
        };
        mount::apply_slice_and_chrome(&mut web_app, init.mount_opts.panel_slice, init.chrome);
        let shared = Rc::new(RefCell::new(web_app));
        mount::register_primary(Rc::clone(&shared), host_ctx);
        shared
    }

    pub async fn start_primary_mount(
        canvas: web_sys::HtmlCanvasElement,
        mount_opts: MountOptions,
        chrome: EmbeddedChrome,
        audio_host: Option<JsValue>,
    ) -> Result<(eframe::WebRunner, Option<egui::Context>), JsValue> {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        theme::sync_document_theme(mount_opts.dark);

        let canvas_for_err = canvas.clone();
        let recovered = if query_flag("fresh") || query_flag("norecover") {
            None
        } else {
            recovery::load_snapshot().await
        };
        let restored = if opfs::available() && !query_flag("fresh") {
            recovery::restore_media().await
        } else {
            0
        };
        webcodecs::probe().await;
        if let Err(err) = import::install_drop_handlers() {
            log::warn!("drop handlers unavailable: {err:?}");
        }

        // Enforce WgpuSetup::Existing only (never allocate a second WebGL context outside @fogbreak/gpu-budget).
        let existing = mount::ensure_existing_wgpu(&canvas)
            .await
            .map_err(|e| JsValue::from_str(&e))?;
        let mut web_options = eframe::WebOptions::default();
        web_options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);
        let demo = !query_flag("empty");

        let audio_cell = Rc::new(RefCell::new(audio_host));
        let ctx_slot: Rc<RefCell<Option<egui::Context>>> = Rc::new(RefCell::new(None));
        let ctx_for_runner = Rc::clone(&ctx_slot);
        let runner = eframe::WebRunner::new();
        let started = runner
            .start(
                canvas.clone(),
                web_options,
                Box::new(move |cc| {
                    *ctx_for_runner.borrow_mut() = Some(cc.egui_ctx.clone());
                    let host = audio_cell.borrow_mut().take();
                    let shared = build_shell(
                        cc,
                        ShellInit {
                            canvas,
                            mount_opts,
                            chrome,
                            recovered,
                            restored,
                            demo,
                            audio_host: host,
                        },
                    );
                    Ok(Box::new(RunnerApp(shared)))
                }),
            )
            .await;

        finish_boot(&canvas_for_err, started.clone());
        started?;
        let ctx = ctx_slot.borrow().clone();
        Ok((runner, ctx))
    }

    pub fn run() {
        let Some(canvas) = host_bridge::find_page_canvas() else {
            // Module loaded for explicit mount_canvas(canvas, opts); do not steal or fail.
            return;
        };
        let dark = theme::initial_dark_mode();
        let embedded = canvas
            .get_attribute("data-embedded-chrome")
            .is_some_and(|v| v == "true");
        let chrome = if embedded {
            EmbeddedChrome::embedded()
        } else {
            EmbeddedChrome::standalone()
        };
        let opts = MountOptions {
            engine_id: mount::ENGINE_ID.to_string(),
            embedded_chrome: embedded,
            dark,
            ..MountOptions::default()
        };
        wasm_bindgen_futures::spawn_local(async move {
            let _ = start_primary_mount(canvas, opts, chrome, None).await;
        });
    }

    fn finish_boot(
        canvas: &web_sys::HtmlCanvasElement,
        started: Result<(), wasm_bindgen::JsValue>,
    ) {
        let msg = started
            .as_ref()
            .err()
            .map(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")));
        if let Some(el) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("fogbreak_loading"))
        {
            match &msg {
                None => el.remove(),
                Some(err) => el.set_text_content(Some(&format!("Failed to start: {err}"))),
            }
        }
        if let Some(err) = msg {
            host_bridge::emit_failed(canvas, &err);
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use web::{Action, WebApp, info, post, repaint, set_context, set_info};

#[cfg(target_arch = "wasm32")]
fn main() {
    web::run();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-film targets wasm32; build with `trunk build --release` inside fogbreak-overlay/");
}
