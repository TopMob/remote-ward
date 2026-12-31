use super::*;
fn completed_video(
    pending: &mut Option<PendingPresentation>,
    outcome: Option<crate::renderer::PresentOutcome>,
    recovery: &Recovery,
    generation: u64,
) -> Option<PendingPresentation> {
    use crate::renderer::PresentOutcome;
    if outcome == Some(PresentOutcome::StillDrawing) {
        return None;
    }
    pending.take().filter(|frame| {
        outcome == Some(PresentOutcome::Presented)
            && recovery.accepts_frame(frame.queued_at, frame.recovery_epoch, generation)
    })
}

#[test]
fn busy_video_commits_once_on_retry_and_rejects_stale_frames() {
    use crate::renderer::PresentOutcome::*;
    let now = Instant::now();
    let recovery = Recovery::new(now);
    let frame = || {
        Some(PendingPresentation {
            queued_at: now,
            recovery_epoch: 7,
            width: 640,
            height: 480,
            latency_us: 100,
            render_start: now,
        })
    };
    let mut pending = frame();
    assert!(completed_video(&mut pending, Some(StillDrawing), &recovery, 7).is_none());
    assert!(completed_video(&mut pending, Some(Presented), &recovery, 7).is_some());
    assert!(completed_video(&mut pending, Some(Presented), &recovery, 7).is_none());
    for (outcome, generation) in [(Some(Presented), 8), (Some(Occluded), 7), (None, 7)] {
        let mut pending = frame();
        assert!(completed_video(&mut pending, outcome, &recovery, generation).is_none());
        assert!(pending.is_none());
    }
}

impl RemoteWardClientApp {
    fn finish_video_present(&mut self, outcome: Option<crate::renderer::PresentOutcome>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let Some(frame) = completed_video(
            &mut session.pending_presentation,
            outcome,
            &session.recovery,
            session.recovery_epoch.load(Ordering::Acquire),
        ) else {
            return;
        };
        self.frames_rendered += 1;
        session.metrics.presented_gap.record(self.last_hud_present);
        session.metrics.presented.fetch_add(1, Ordering::Relaxed);
        if !session.recovery.has_presented() {
            let now = Instant::now();
            let timing = session.startup.summary(now);
            session.metrics.startup_us.store(
                (now - session.startup.started).as_micros() as u64,
                Ordering::Relaxed,
            );
            tracing::info!(
                %timing,
                session_id = session.session_id,
                width = frame.width,
                height = frame.height,
                "first frame presented"
            );
            self.launcher_ui.hud.startup = Some(timing);
        }
        let was_live = session.accepts_input();
        session
            .recovery
            .present(session.recovery.epoch(), Instant::now());
        let live =
            session.recovery.status() == Status::Live && session.is_running.load(Ordering::Acquire);
        if live {
            self.auto_reconnect = None;
        }
        self.clear_stream_notice = !was_live && live;
        session.input_suspended.store(!live, Ordering::Release);
        let render_us = frame
            .render_start
            .elapsed()
            .as_micros()
            .min(u32::MAX as u128) as u32;
        session
            .metrics
            .render_us
            .store(render_us, Ordering::Relaxed);
        session.metrics.decode_us.store(
            frame.latency_us.min(u32::MAX as u64) as u32,
            Ordering::Relaxed,
        );
        tracing::trace!(render_us, decode_us = frame.latency_us, "present submitted");
    }

    fn remote_cursor_for_draw(&self) -> Option<(Arc<DecodedCursorShape>, i32, i32)> {
        if self.launcher_ui.show_overlay
            || self.stream_notice().is_some()
            || self.launcher_ui.relative_mouse
        {
            return None;
        }
        let session = self.session.as_ref()?;
        session.cursor_state.lock().render_snapshot()
    }

    pub(super) fn sync_remote_cursor_visibility(&mut self) {
        let focused = self.window.as_ref().is_some_and(Window::has_focus);
        let has_remote_cursor = focused && self.remote_cursor_for_draw().is_some();
        let should_hide = has_remote_cursor && !self.mouse_captured;
        if should_hide && !self.os_cursor_hidden_for_remote {
            if let Some(ref window) = self.window {
                window.set_cursor_visible(false);
            }
            self.os_cursor_hidden_for_remote = true;
        } else if !should_hide && self.os_cursor_hidden_for_remote {
            if !self.mouse_captured {
                if let Some(ref window) = self.window {
                    window.set_cursor_visible(true);
                }
            }
            self.os_cursor_hidden_for_remote = false;
        }
    }

    fn draw_remote_cursor(&mut self) -> bool {
        let Some((shape, cx, cy)) = self.remote_cursor_for_draw() else {
            return true;
        };
        let draw_res = self.renderer.as_mut().map(|d3d11| {
            d3d11.draw_cursor(
                shape.shape_id,
                shape.width,
                shape.height,
                shape.hotspot_x,
                shape.hotspot_y,
                &shape.rgba,
                cx,
                cy,
            )
        });
        if let Some(Err(e)) = draw_res {
            if self.renderer.as_ref().is_some_and(|r| r.is_device_lost()) {
                self.handle_renderer_error("cursor draw", &e);
                return false;
            }
            tracing::warn!("Ошибка отрисовки курсора: {:?}", e);
        }
        true
    }

    pub(super) fn get_hwnd(&self) -> Option<HWND> {
        let window = self.window.as_ref()?;
        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                return Some(HWND(win32_handle.hwnd.get() as *mut _));
            }
        }
        None
    }

    pub(super) fn get_letterbox(&self) -> (f64, f64, f64, f64) {
        if let Some(hwnd) = self.get_hwnd() {
            let mut rect = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
                let dest_w = (rect.right - rect.left) as f64;
                let dest_h = (rect.bottom - rect.top) as f64;
                let (host_w, host_h) = if self.last_frame_size.0 > 0 && self.last_frame_size.1 > 0 {
                    (self.last_frame_size.0 as f64, self.last_frame_size.1 as f64)
                } else {
                    (2560.0, 1440.0)
                };

                if dest_w > 0.0 && dest_h > 0.0 && host_w > 0.0 && host_h > 0.0 {
                    let scale = (dest_w / host_w).min(dest_h / host_h);
                    let target_w = (host_w * scale).round();
                    let target_h = (host_h * scale).round();
                    let offset_x = ((dest_w - target_w) / 2.0).round();
                    let offset_y = ((dest_h - target_h) / 2.0).round();
                    return (offset_x, offset_y, target_w, target_h);
                }
            }
        }
        (0.0, 0.0, 1920.0, 1080.0)
    }

    pub fn set_fullscreen_mode(&mut self, fullscreen: bool) {
        let window = match self.window.as_ref() {
            Some(w) => w,
            None => return,
        };

        if fullscreen {
            tracing::info!(
                "Переключение окна в честный полноэкранный режим (Borderless Fullscreen)..."
            );
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));

            // Гарантируем через Win32 API, что окно занимает весь физический экран монитора
            if let Some(hwnd) = self.get_hwnd() {
                unsafe {
                    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                        let rc = mi.rcMonitor;
                        let w = rc.right - rc.left;
                        let h = rc.bottom - rc.top;

                        let style = GetWindowLongW(hwnd, GWL_STYLE);
                        let clean_style = (style
                            & !(WS_CAPTION.0 as i32
                                | WS_THICKFRAME.0 as i32
                                | WS_MINIMIZEBOX.0 as i32
                                | WS_MAXIMIZEBOX.0 as i32
                                | WS_SYSMENU.0 as i32))
                            | WS_POPUP.0 as i32;
                        SetWindowLongW(hwnd, GWL_STYLE, clean_style);

                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOP,
                            rc.left,
                            rc.top,
                            w,
                            h,
                            SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                        );
                        let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
                        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(hwnd);

                        let resize_res =
                            self.renderer.as_mut().map(|r| r.resize(w as u32, h as u32));
                        if let Some(Err(e)) = resize_res {
                            let _ = self.handle_renderer_error("fullscreen resize", &e);
                        }
                    }
                }
            }
        } else {
            tracing::info!("Возврат окна в режим компактного лаунчера (1080x700 logical)...");
            window.set_fullscreen(None);
            let scale = window.scale_factor().max(0.5);
            let desired_w = (1080.0 * scale).round() as i32;
            let desired_h = (700.0 * scale).round() as i32;

            if let Some(hwnd) = self.get_hwnd() {
                unsafe {
                    let style = GetWindowLongW(hwnd, GWL_STYLE);
                    if style & WS_POPUP.0 as i32 != 0 {
                        let windowed_style = (style & !(WS_POPUP.0 as i32))
                            | (WS_OVERLAPPED.0 as i32
                                | WS_CAPTION.0 as i32
                                | WS_SYSMENU.0 as i32
                                | WS_MINIMIZEBOX.0 as i32
                                | WS_THICKFRAME.0 as i32
                                | WS_MAXIMIZEBOX.0 as i32);
                        SetWindowLongW(hwnd, GWL_STYLE, windowed_style);
                    }

                    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let (x, y, win_w, win_h) = if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                        let work = mi.rcWork;
                        let work_w = (work.right - work.left).max(1);
                        let work_h = (work.bottom - work.top).max(1);
                        let w = desired_w.min(work_w);
                        let h = desired_h.min(work_h);
                        (
                            work.left + (work_w - w) / 2,
                            work.top + (work_h - h) / 2,
                            w,
                            h,
                        )
                    } else {
                        (100, 100, desired_w, desired_h)
                    };

                    let _ = SetWindowPos(
                        hwnd,
                        HWND_NOTOPMOST,
                        x,
                        y,
                        win_w,
                        win_h,
                        SWP_NOZORDER | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                    );
                }
            }
            let inner = window.inner_size();
            if inner.width > 0 && inner.height > 0 {
                let resize_res = self
                    .renderer
                    .as_mut()
                    .map(|r| r.resize(inner.width, inner.height));
                if let Some(Err(e)) = resize_res {
                    let _ = self.handle_renderer_error("windowed resize", &e);
                }
            }
        }
    }

    pub(super) fn reset_egui_after_renderer_recreate(&mut self) {
        let egui_ctx = egui::Context::default();
        LauncherUI::setup_theme(&egui_ctx);
        self.egui_ctx = egui_ctx;
        if let Some(ref window) = self.window {
            self.egui_winit_state = Some(egui_winit::State::new(
                self.egui_ctx.clone(),
                egui::ViewportId::ROOT,
                window,
                Some(window.scale_factor() as f32),
                None,
                None,
            ));
        } else {
            self.egui_winit_state = None;
        }
    }

    pub(super) fn drop_session_gpu_frames(&mut self) {
        if let Some(ref mut session) = self.session {
            session.frame_queue.clear();
        }
    }

    pub(super) fn try_recreate_renderer(&mut self, force_now: bool) {
        if self.renderer.is_some() {
            return;
        }
        if !force_now && self.last_renderer_retry.elapsed() < Duration::from_millis(500) {
            return;
        }

        let Some(hwnd) = self.get_hwnd() else {
            return;
        };
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let inner_size = window.inner_size();
        if inner_size.width == 0 || inner_size.height == 0 {
            return;
        }

        self.last_renderer_retry = Instant::now();
        match crate::renderer::D3D11Renderer::new(hwnd, inner_size.width, inner_size.height) {
            Ok(mut new_r) => {
                self.launcher_ui.tearing_supported = new_r.tearing_supported;
                new_r.set_cas_strength(self.app_config.cas_sharpening);
                new_r.set_fastsync_enabled(self.app_config.fastsync_tearing);
                self.probe_decoders(new_r.device());
                self.renderer = Some(new_r);
                self.reset_egui_after_renderer_recreate();
                if let Some(ref session) = self.session {
                    session.reset_decoder(&self.launcher_ui.decoder_probe);
                }
                tracing::info!("D3D11Renderer и egui контекст успешно пересозданы");
            }
            Err(e) => {
                tracing::warn!(
                    "Не удалось пересоздать D3D11Renderer (повтор через 500 мс): {:?}",
                    e
                );
            }
        }
    }

    pub(super) fn probe_decoders(&mut self, device: &ID3D11Device) {
        let probe = Arc::new(DecoderProbe::new(device.clone()));
        self.launcher_ui.decoder_probe = probe.clone();
        tokio::task::spawn_blocking(move || probe.routes());
    }

    fn suspend_video_input(&mut self) {
        if let Some(session) = &self.session {
            if !session.input_suspended.swap(true, Ordering::AcqRel) {
                session.request_refresh();
                self.release_held_inputs();
            }
        }
    }

    pub(super) fn recreate_stream_renderer(&mut self) {
        self.drop_session_gpu_frames();
        self.renderer = None;
        self.visibility.dxgi_occluded = false;
        self.launcher_ui.decoder_probe = Arc::default();
        self.try_recreate_renderer(true);
    }

    pub(super) fn handle_renderer_error(
        &mut self,
        context: &str,
        err: &windows::core::Error,
    ) -> bool {
        self.suspend_video_input();
        let is_lost = self.renderer.as_ref().is_some_and(|r| r.is_device_lost());
        if is_lost {
            if let Some(session) = self.session.as_mut() {
                session.recovery.device_lost(Instant::now());
            }
            tracing::warn!(
                "Обнаружен сброс GPU устройства (DXGI_ERROR_DEVICE_REMOVED) в {}: {:?}",
                context,
                err
            );
            self.recreate_stream_renderer();
            true
        } else {
            tracing::warn!("Ошибка D3D11 ({}): {:?}", context, err);
            false
        }
    }

    pub(super) fn paint_egui_and_present(
        &mut self,
        screen_w: u32,
        screen_h: u32,
        draw_data: Option<EguiDrawData>,
        context: &str,
    ) -> Option<crate::renderer::PresentOutcome> {
        use crate::renderer::PresentOutcome;
        if let Some(data) = draw_data {
            let clipped = self.egui_ctx.tessellate(data.shapes, data.pixels_per_point);
            let paint_res = {
                let d3d11 = self.renderer.as_mut()?;
                if let Err(e) = d3d11.update_egui_textures(&data.textures_delta) {
                    tracing::debug!("Ошибка обновления текстур egui ({}): {:?}", context, e);
                }
                let result = d3d11.paint_egui(screen_w, screen_h, data.pixels_per_point, &clipped);
                d3d11.free_egui_textures(&data.textures_delta.free);
                result
            };

            if let Err(e) = paint_res {
                if self.handle_renderer_error(context, &e) {
                    return None;
                }
                log_egui_paint_error(&mut self.last_egui_paint_err_log, context, &e);
            }
        }

        let present_res = self.renderer.as_ref()?.submit();
        match present_res {
            Ok(outcome) => {
                self.visibility.dxgi_occluded = outcome == PresentOutcome::Occluded;
                if outcome == PresentOutcome::StillDrawing {
                    self.needs_redraw = true;
                }
                Some(outcome)
            }
            Err(e) => {
                self.visibility.dxgi_occluded = false;
                if let Some(session) = &mut self.session {
                    session
                        .recovery
                        .present_failed(session.recovery_epoch.load(Ordering::Acquire));
                }
                self.handle_renderer_error(context, &e);
                None
            }
        }
    }
}
impl ApplicationHandler<tray::Event> for RemoteWardClientApp {
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.keyboard.pause();
        self.shortcuts.take();
        self.tray.take();
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            // Лаунчер открывается в современном окне 1080x700 с минимальным размером 880x580
            use winit::platform::windows::IconExtWindows;
            let icon = winit::window::Icon::from_resource(1, None)
                .inspect_err(|e| tracing::warn!("Failed to load app icon: {e}"))
                .ok();
            let window_attributes = Window::default_attributes()
                .with_window_icon(icon.clone())
                .with_taskbar_icon(icon)
                .with_title("Remote-Ward")
                .with_class_name(tray::WINDOW_CLASS)
                .with_visible(!self.windows_launch)
                .with_inner_size(winit::dpi::LogicalSize::new(1080.0, 700.0))
                .with_min_inner_size(winit::dpi::LogicalSize::new(880.0, 580.0))
                .with_resizable(true)
                .with_drag_and_drop(false);

            match event_loop.create_window(window_attributes) {
                Ok(window) => {
                    tracing::info!("Окно лаунчера Remote-Ward успешно создано (1080x700)");
                    window.set_cursor_visible(true);
                    let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);

                    if !self.windows_launch {
                        if let Ok(handle) = window.window_handle() {
                            if let RawWindowHandle::Win32(win32_handle) = handle.as_raw() {
                                let hwnd = HWND(win32_handle.hwnd.get() as *mut _);

                                let inner_size = window.inner_size();
                                let render_w = if inner_size.width > 0 {
                                    inner_size.width
                                } else {
                                    1080
                                };
                                let render_h = if inner_size.height > 0 {
                                    inner_size.height
                                } else {
                                    700
                                };
                                match crate::renderer::D3D11Renderer::new(hwnd, render_w, render_h)
                                {
                                    Ok(mut d3d11) => {
                                        tracing::info!("Аппаратный рендерер Direct3D 11 для лаунчера и стрима готов!");
                                        self.launcher_ui.tearing_supported =
                                            d3d11.tearing_supported;
                                        d3d11.set_cas_strength(self.app_config.cas_sharpening);
                                        d3d11
                                            .set_fastsync_enabled(self.app_config.fastsync_tearing);
                                        self.probe_decoders(d3d11.device());
                                        self.renderer = Some(d3d11);
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Не удалось инициализировать D3D11: {:?}",
                                            e
                                        );
                                        self.last_renderer_retry = Instant::now();
                                    }
                                }
                            }
                        }
                    }

                    // Инициализация egui-winit состояния
                    let egui_state = egui_winit::State::new(
                        self.egui_ctx.clone(),
                        egui::ViewportId::ROOT,
                        &window,
                        Some(window.scale_factor() as f32),
                        None,
                        None,
                    );
                    self.egui_winit_state = Some(egui_state);
                    self.window = Some(window);
                    if let (Some(hwnd), Some(proxy)) = (self.get_hwnd(), self.tray_proxy.clone()) {
                        self.tray = Tray::new(hwnd, proxy)
                            .inspect_err(|error| {
                                tracing::warn!(%error, "tray initialization failed");
                            })
                            .ok();
                    }
                    let tray_ready = self.tray.as_mut().is_some_and(Tray::register);
                    let windows_launch = std::mem::take(&mut self.windows_launch);
                    if !tray_ready {
                        self.tray_failed();
                    } else if windows_launch {
                        self.window_hidden = true;
                    }
                    if windows_launch && self.app_config.autostart_host {
                        self.toggle_host();
                    }
                }
                Err(e) => {
                    tracing::error!("Ошибка создания окна приложения: {:?}", e);
                }
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: tray::Event) {
        self.launcher_next_draw = None;
        if self.closing {
            return;
        }
        match event {
            tray::Event::Wake => {}
            tray::Event::Open => self.show_launcher(),
            tray::Event::ExplorerRestarted => {
                if self.tray.as_mut().is_some_and(Tray::register) {
                    self.launcher_ui.tray_error = None;
                } else {
                    self.tray_failed();
                }
            }
            tray::Event::HostChanged => self.update_host_status(),
            tray::Event::Service(status) => {
                self.launcher_ui.service = status;
                self.update_host_status();
            }
            tray::Event::Menu => {
                self.update_host_status();
                if let Some(tray) = self.tray.as_ref() {
                    if let Err(error) = tray.open_menu() {
                        tracing::warn!(%error, "tray menu failed");
                    }
                }
            }
            tray::Event::Action(action) => {
                self.update_host_status();
                match action {
                    tray::MenuAction::Open => self.show_launcher(),
                    tray::MenuAction::ToggleHost => self.toggle_host(),
                    tray::MenuAction::Exit => self.request_exit(event_loop),
                }
            }
        }
    }

    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        _: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if !self.mouse_captured
            || self.launcher_ui.show_overlay
            || !self.window.as_ref().is_some_and(Window::has_focus)
            || !self
                .session
                .as_ref()
                .is_some_and(StreamingSession::accepts_input)
        {
            return;
        }
        if let (Some(session), winit::event::DeviceEvent::MouseMotion { delta: (x, y) }) =
            (&self.session, event)
        {
            let (dx, dy) = (x as i32, y as i32);
            if dx != 0 || dy != 0 {
                let _ = session
                    .input_tx
                    .send(InputEvent::MouseMoveRelative { dx, dy });
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        self.launcher_next_draw = None;
        if matches!(&event, WindowEvent::CloseRequested) {
            if !self.closing
                && self.session.is_none()
                && self.connecting_target.is_none()
                && self.auto_reconnect.is_none()
            {
                self.hide_launcher();
            } else {
                self.request_exit(event_loop);
            }
            return;
        }

        if matches!(
            event,
            WindowEvent::KeyboardInput {
                is_synthetic: true,
                ..
            }
        ) && self.session.is_some()
        {
            return;
        }
        let is_overlay = self.launcher_ui.show_overlay || self.stream_notice().is_some();
        if let WindowEvent::DroppedFile(path) = &event {
            if let Some(session) = &self.session {
                if let Some(peer) = session.transfer.clone() {
                    if !self.launcher_ui.show_overlay {
                        self.toggle_hud_overlay();
                    }
                    self.launcher_ui.hud.open_files();
                    peer.send(path.clone());
                }
            } else if self.launcher_ui.active_tab == LauncherTab::Host {
                if let Some(peer) = &self.launcher_ui.host_transfer {
                    peer.send(path.clone());
                }
            }
            return;
        }
        let is_streaming = self
            .session
            .as_ref()
            .is_some_and(StreamingSession::accepts_input)
            && !is_overlay;
        let forward_input = is_streaming && self.window.as_ref().is_some_and(Window::has_focus);

        // #25: Перехватываем Ctrl+Shift+O, Esc (при открытом оверлее) и потерю фокуса ДО egui_winit_state,
        // чтобы виджеты egui не могли поглотить системные хоткеи HUD или оставить залипшие клавиши.
        match &event {
            WindowEvent::Occluded(hidden) => self.visibility.occluded = *hidden,
            WindowEvent::Resized(_) => {
                self.visibility.resized = Some(Instant::now());
                self.needs_redraw = true;
            }
            WindowEvent::ModifiersChanged(mods) => self.modifiers = mods.state(),
            WindowEvent::Focused(true) => {
                self.last_cursor_pixel = None;
                self.sync_stream_input();
                self.sync_remote_cursor_visibility();
            }
            WindowEvent::Focused(false) => {
                self.modifiers = Default::default();
                self.last_cursor_pixel = None;
                self.launcher_ui.recording = None;
                self.release_held_inputs();
                self.sync_remote_cursor_visibility();
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                if let PhysicalKey::Code(key_code) = key_event.physical_key {
                    let is_pressed = key_event.state == ElementState::Pressed;
                    if is_streaming {
                        if !forward_input || shortcuts::injected_window_input() {
                            return;
                        }
                        self.keyboard
                            .window_key(key_code, is_pressed, key_event.repeat);
                        return;
                    }
                    let binding = crate::config::Binding::new(key_code, self.modifiers);
                    if let Some(action) = self.launcher_ui.recording {
                        use crate::launcher::ShortcutAction;
                        if !is_pressed || key_event.repeat {
                            return;
                        }
                        if key_code == KeyCode::Escape {
                            self.launcher_ui.recording = None;
                            return;
                        }
                        if matches!(
                            key_code,
                            KeyCode::ControlLeft
                                | KeyCode::ControlRight
                                | KeyCode::ShiftLeft
                                | KeyCode::ShiftRight
                                | KeyCode::AltLeft
                                | KeyCode::AltRight
                        ) {
                            return;
                        }
                        if !binding.valid() || self.modifiers.super_key() {
                            self.launcher_ui.binding_error = Some("Выберите другое сочетание");
                            return;
                        }
                        let other = match action {
                            ShortcutAction::Menu => self.app_config.monitor(),
                            ShortcutAction::Monitor => self.app_config.menu(),
                        };
                        if binding == other {
                            self.launcher_ui.binding_error = Some("Сочетание уже занято");
                            return;
                        }
                        match action {
                            ShortcutAction::Menu => self.app_config.menu_binding = Some(binding),
                            ShortcutAction::Monitor => {
                                self.app_config.monitor_binding = Some(binding)
                            }
                        }
                        self.app_config.save();
                        self.launcher_ui.recording = None;
                        return;
                    }
                    if is_overlay
                        && (key_code == KeyCode::Escape || binding == self.app_config.menu())
                        && is_pressed
                        && !key_event.repeat
                        && self
                            .session
                            .as_ref()
                            .is_some_and(StreamingSession::accepts_input)
                    {
                        if key_code == KeyCode::Escape {
                            if self.egui_ctx.memory(|m| m.any_popup_open()) {
                                self.egui_ctx.memory_mut(|m| m.close_popup());
                                self.hud_dirty = true;
                                return;
                            }
                            if self.launcher_ui.hud.close_panel() {
                                self.hud_dirty = true;
                                return;
                            }
                        }
                        self.toggle_hud_overlay();
                        return;
                    }
                }
            }
            _ => {}
        }

        // Feed window events to egui only when the launcher or an overlay/notice consumes them.
        if self.session.is_none() || is_overlay {
            if let Some(ref window) = self.window {
                if let Some(ref mut state) = self.egui_winit_state {
                    let response = state.on_window_event(window, &event);
                    if is_overlay && response.repaint {
                        self.hud_dirty = true;
                    }
                    if response.consumed {
                        return;
                    }
                }
            }
        }

        match event {
            WindowEvent::Resized(size) => {
                let resize_res = self
                    .renderer
                    .as_mut()
                    .map(|r| r.resize(size.width, size.height));
                if let Some(Err(e)) = resize_res {
                    let _ = self.handle_renderer_error("WindowEvent::Resized", &e);
                }
            }

            WindowEvent::Focused(_) => {}

            WindowEvent::CursorMoved { position, .. } => {
                if let Some(ref session) = self.session {
                    if forward_input && !self.mouse_captured {
                        let (ox, oy, tw, th) = self.get_letterbox();
                        let pixel = cursor_pixel(
                            (position.x, position.y),
                            (ox, oy, tw, th),
                            self.last_frame_size,
                        );
                        self.cursor_in_bar = pixel.is_none();
                        if let Some((host_x, host_y)) = pixel {
                            if self.last_cursor_pixel != Some((host_x, host_y)) {
                                self.last_cursor_pixel = Some((host_x, host_y));
                                let _ = session.input_tx.send(InputEvent::MouseMoveAbsolute {
                                    x: host_x,
                                    y: host_y,
                                });
                            }
                        } else {
                            self.last_cursor_pixel = None;
                        }
                    }
                }
            }

            WindowEvent::MouseInput {
                state: btn_state,
                button,
                ..
            } => {
                self.last_cursor_pixel = None;
                if let Some(ref session) = self.session {
                    if forward_input
                        && (self.mouse_captured
                            || !self.cursor_in_bar
                            || btn_state == ElementState::Released)
                    {
                        let mb = match button {
                            WinitMouseButton::Left => MouseButton::Left,
                            WinitMouseButton::Right => MouseButton::Right,
                            WinitMouseButton::Middle => MouseButton::Middle,
                            WinitMouseButton::Back => MouseButton::X1,
                            WinitMouseButton::Forward => MouseButton::X2,
                            _ => return,
                        };

                        let state = match btn_state {
                            ElementState::Pressed => ButtonState::Pressed,
                            ElementState::Released => ButtonState::Released,
                        };

                        self.held_mouse.forward(&session.input_tx, mb, state);
                    }
                }
            }

            WindowEvent::MouseWheel { delta, .. } => {
                self.last_cursor_pixel = None;
                if let Some(ref session) = self.session {
                    if forward_input && (self.mouse_captured || !self.cursor_in_bar) {
                        let (delta_x, delta_y) = match delta {
                            winit::event::MouseScrollDelta::LineDelta(x, y) => {
                                ((x * 120.0) as i16, (y * 120.0) as i16)
                            }
                            winit::event::MouseScrollDelta::PixelDelta(pos) => {
                                (pos.x as i16, pos.y as i16)
                            }
                        };
                        let _ = session
                            .input_tx
                            .send(InputEvent::MouseWheel { delta_y, delta_x });
                    }
                }
            }

            WindowEvent::RedrawRequested => {
                self.needs_redraw = true;
                if let Some(ref window) = self.window {
                    window.pre_present_notify();
                }
            }

            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.update_host_status();
        if self.closing {
            if let Some(deadline) = self.exit_deadline {
                if self.host_handle.is_none() && Instant::now() >= deadline {
                    event_loop.exit();
                } else {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                }
            } else if self.host_handle.is_none() {
                event_loop.exit();
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(
                    Instant::now() + Duration::from_millis(33),
                ));
            }
            return;
        }
        if self.window_hidden {
            event_loop.set_control_flow(if self.host_handle.is_some() {
                ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(300))
            } else {
                ControlFlow::Wait
            });
            return;
        }
        if self.visibility.dxgi_occluded && !self.visibility.occluded {
            if let Some(renderer) = &self.renderer {
                match renderer.still_occluded() {
                    Ok(hidden) => {
                        if !hidden {
                            self.needs_redraw = true;
                        }
                        self.visibility.dxgi_occluded = hidden;
                    }
                    Err(error) => {
                        self.visibility.dxgi_occluded = false;
                        self.handle_renderer_error("occlusion check", &error);
                    }
                }
            }
        }
        self.update_stream_health();
        self.maintain_keyboard_worker();
        if self.keyboard.take_monitor()
            && self.last_monitor_switch.elapsed() >= Duration::from_millis(300)
        {
            if let Some(session) = self.session.as_ref().filter(|s| s.accepts_input()) {
                self.last_monitor_switch = Instant::now();
                session.switch_monitor();
            }
        }
        if self.keyboard.hud_requested()
            && !self.launcher_ui.show_overlay
            && self
                .session
                .as_ref()
                .is_some_and(StreamingSession::accepts_input)
        {
            self.toggle_hud_overlay();
        }
        self.sync_stream_input();
        if let Some(ref session) = self.session {
            let rev = session.cursor_state.lock().revision;
            if rev != self.last_cursor_revision {
                self.last_cursor_revision = rev;
                if !self.launcher_ui.show_overlay
                    && self.stream_notice().is_none()
                    && !self.launcher_ui.relative_mouse
                {
                    self.needs_redraw = true;
                }
            }
        }
        self.sync_remote_cursor_visibility();
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(32),
        ));

        // 1. Автоматическое переподключение в полноэкранном режиме по расписанию backoff
        if self.session.is_none() && self.session_rx.is_none() {
            let next_target = self.auto_reconnect.as_mut().and_then(|(target, ar)| {
                ar.poll_ready(Instant::now())
                    .map(|attempt| (target.clone(), attempt))
            });
            if let Some((target, attempt)) = next_target {
                tracing::info!(attempt, %target, "attempting fullscreen auto-reconnect");
                self.start_connection(target);
            }
        }

        // 2. Проверяем результат асинхронного подключения
        if let Some(ref mut rx) = self.session_rx {
            self.launcher_next_draw = None;
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    Some(Err("Фоновая задача подключения завершилась".into()))
                }
                Err(mpsc::error::TryRecvError::Empty) => None,
            };
            if let Some(res) = result {
                self.session_rx = None;
                self.connecting_target = None;
                self.pending_cancel = None;
                if let Some(task) = self.connection_task.take() {
                    finish_tasks(vec![task]);
                }
                match res {
                    Ok(session) => {
                        let was_reconnecting = self.auto_reconnect.is_some();
                        if !was_reconnecting {
                            tracing::info!(
                                "Подключение успешно! Разворачиваем окно в полноэкранный стрим."
                            );
                            self.set_fullscreen_mode(true);
                        } else {
                            tracing::info!("Автопереподключение успешно в полноэкранном режиме.");
                        }

                        if let Some(ref window) = self.window {
                            window.set_cursor_visible(true);
                            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                        }
                        self.keyboard.reset();
                        self.keyboard.configure(&self.app_config);
                        self.last_cursor_pixel = None;
                        self.last_cursor_revision = 0;
                        self.os_cursor_hidden_for_remote = false;
                        self.frames_rendered = 0;
                        self.last_fps = 0;
                        self.last_stats_instant = Instant::now();
                        // Renderer replacement can race the asynchronous handshake.
                        let current = &self.launcher_ui.decoder_probe;
                        if !session.initial_probe.ptr_eq(&Arc::downgrade(current)) {
                            session.reset_decoder(current);
                        }
                        self.launcher_ui.hud.sound = session.sound.clone();
                        self.launcher_ui.hud.clipboard = session.clipboard.clone();
                        self.launcher_ui.hud.transfer = session.transfer.clone();
                        self.session = Some(session);
                        self.sync_stream_input();
                        self.sync_remote_cursor_visibility();
                    }
                    Err(err) => {
                        tracing::warn!("Не удалось подключиться к хосту: {}", err);
                        if let Some((_, ref mut ar)) = self.auto_reconnect {
                            if !ar.on_failure(Instant::now(), err.clone()) {
                                let last = ar.last_error().unwrap_or(&err).to_string();
                                self.failed_session(format!(
                                    "Не удалось переподключиться после {} попыток: {}",
                                    health::AutoReconnect::MAX_ATTEMPTS,
                                    last
                                ));
                            }
                        } else {
                            self.failed_session(format!("Ошибка подключения: {err}"));
                        }
                    }
                }
            }
        }

        // 3. Отрисовка кадров
        let (screen_w, screen_h) = match self.window.as_ref() {
            Some(w) => {
                let sz = w.inner_size();
                (sz.width, sz.height)
            }
            None => return,
        };

        if self
            .session
            .as_ref()
            .is_some_and(|s| !s.is_running.load(Ordering::Acquire))
        {
            let reason = self
                .session
                .as_ref()
                .and_then(|s| s.disconnect_reason.lock().take());
            match reason.as_deref() {
                Some("host_stopped") => self.failed_session("Хост завершил сеанс.".into()),
                Some("session_timeout") => {
                    self.begin_auto_reconnect("Хост закрыл сеанс по тайм-ауту.".into())
                }
                _ => self.failed_session("Хост завершил подключение.".into()),
            }
            return;
        }

        if screen_w == 0 || screen_h == 0 {
            self.suspend_video_input();
            return;
        }
        if let Some(renderer) = self.renderer.as_mut() {
            if let Err(e) = renderer.resize(screen_w, screen_h) {
                self.handle_renderer_error("resize retry", &e);
                return;
            }
        }
        if self.session.is_some() || self.auto_reconnect.is_some() {
            self.launcher_next_draw = None;
            // #28: Повторная инициализация рендерера с кулдауном 500 мс, если устройство было потеряно
            if self.renderer.is_none() {
                self.try_recreate_renderer(false);
            }

            // Режим СТРИМИНГА (или полноэкранного переподключения)
            let mut latest_frame: Option<StreamFrame> = None;
            if let Some(ref mut session) = self.session {
                let mut drained = std::mem::take(&mut self.drained_frames);
                session.frame_queue.drain_into(&mut drained);
                for frame in drained.drain(..) {
                    if !session.recovery.accepts_frame(
                        frame.queued_at,
                        frame.recovery_epoch,
                        session.recovery_epoch.load(Ordering::Acquire),
                    ) {
                        if let StreamFrameData::Cpu { data } = frame.payload {
                            let _ = session.buf_pool_tx.try_send(data);
                        }
                        continue;
                    }
                    // Если в очереди было несколько кадров, возвращаем пропущенные CPU-буферы в пул
                    // (GPU-текстуры освобождаются немедленно при замене Option)
                    if let Some(prev) = latest_frame.replace(frame) {
                        if let StreamFrameData::Cpu { data } = prev.payload {
                            let _ = session.buf_pool_tx.try_send(data);
                        }
                    }
                }
                self.drained_frames = drained;
            }

            let handle_hud_action = |app: &mut Self, action: LauncherAction| -> bool {
                match action {
                    LauncherAction::Disconnect => {
                        app.disconnect_to_launcher();
                        true
                    }
                    LauncherAction::Retry => {
                        app.reconnect_manually();
                        true
                    }
                    LauncherAction::SwitchMonitor => {
                        if let Some(session) = &app.session {
                            session.switch_monitor();
                        }
                        false
                    }
                    LauncherAction::TogglePrivacyDisplay => {
                        if let Some(session) = &app.session {
                            session.toggle_privacy_display();
                        }
                        false
                    }
                    LauncherAction::SelectMonitor(idx) => {
                        if let Some(session) = &app.session {
                            session.select_monitor(idx);
                        }
                        false
                    }
                    LauncherAction::HideHud => {
                        app.toggle_hud_overlay();
                        false
                    }
                    LauncherAction::ToggleSound => {
                        if let Some(session) = &app.session {
                            let enabled = session.sound.toggle();
                            session.sound.confirmed.store(false, Ordering::Release);
                            let _ = session
                                .control_tx
                                .send(ControlMessage::SetHostAudioEnabled {
                                    session_id: session.session_id,
                                    enabled,
                                });
                        }
                        false
                    }
                    LauncherAction::ToggleMic => {
                        if let Some(session) = &app.session {
                            session.toggle_mic();
                        }
                        false
                    }
                    _ => false,
                }
            };

            if let Some(frame) = latest_frame {
                if let Some(session) = &mut self.session {
                    session.pending_presentation = None;
                }
                self.launcher_ui.hud.gpu = matches!(&frame.payload, StreamFrameData::Gpu { .. });
                self.last_decode_ms = frame.latency_us as f64 / 1000.0;
                self.last_frame_size = (frame.width, frame.height);

                let overlay_draw_data =
                    if self.launcher_ui.show_overlay || self.stream_notice().is_some() {
                        let (hud_action, draw_data) = self.build_hud_draw_data();
                        if handle_hud_action(self, hud_action) {
                            if let StreamFrameData::Cpu { data } = frame.payload {
                                if let Some(ref session) = self.session {
                                    let _ = session.buf_pool_tx.try_send(data);
                                }
                            }
                            return;
                        }
                        if self.launcher_ui.show_overlay || self.stream_notice().is_some() {
                            draw_data
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                let cas_strength = self.app_config.cas_sharpening;
                let fastsync_tearing = self.app_config.fastsync_tearing;
                let render_start = Instant::now();
                let mut draw_res = None;

                if let Some(ref mut d3d11) = self.renderer {
                    d3d11.set_cas_strength(cas_strength);
                    d3d11.set_fastsync_enabled(fastsync_tearing);
                    match frame.payload {
                        StreamFrameData::Gpu {
                            texture,
                            subresource,
                            lease,
                            crop,
                        } => {
                            draw_res = Some(d3d11.draw_nv12_texture(
                                &texture,
                                subresource,
                                crop,
                                frame.width,
                                frame.height,
                            ));
                            drop(texture);
                            drop(lease);
                        }
                        StreamFrameData::Cpu { data } => {
                            draw_res = Some(d3d11.draw_nv12(&data, frame.width, frame.height));
                            if let Some(ref session) = self.session {
                                let _ = session.buf_pool_tx.try_send(data);
                            }
                        }
                    }
                } else if let StreamFrameData::Cpu { data } = frame.payload {
                    if let Some(ref session) = self.session {
                        let _ = session.buf_pool_tx.try_send(data);
                    }
                }

                let drew_frame = matches!(draw_res, Some(Ok(true)));
                if let Some(Err(e)) = draw_res {
                    if self.handle_renderer_error("video draw", &e) {
                        return;
                    }
                }

                if !drew_frame {
                    if let Some(renderer) = self.renderer.as_mut() {
                        renderer.clear([0., 0., 0., 1.]);
                    }
                    self.suspend_video_input();
                } else if !self.draw_remote_cursor() {
                    return;
                }
                if drew_frame {
                    if let Some(session) = &mut self.session {
                        session.pending_presentation = Some(PendingPresentation {
                            queued_at: frame.queued_at,
                            recovery_epoch: frame.recovery_epoch,
                            width: frame.width,
                            height: frame.height,
                            latency_us: frame.latency_us,
                            render_start,
                        });
                    }
                }
                if self.renderer.is_some() {
                    let outcome = self.paint_egui_and_present(
                        screen_w,
                        screen_h,
                        overlay_draw_data,
                        "HUD over video",
                    );
                    if outcome == Some(crate::renderer::PresentOutcome::Presented) {
                        self.last_hud_present = Instant::now();
                    }
                    self.finish_video_present(outcome);
                    match outcome {
                        Some(crate::renderer::PresentOutcome::Presented) => {
                            self.needs_redraw = false;
                        }
                        Some(crate::renderer::PresentOutcome::StillDrawing) => {
                            if let Some(session) = self.session.as_ref().filter(|_| drew_frame) {
                                session
                                    .metrics
                                    .video_present_busy
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            self.needs_redraw = true;
                            event_loop.set_control_flow(ControlFlow::WaitUntil(
                                Instant::now() + Duration::from_millis(4),
                            ));
                        }
                        Some(crate::renderer::PresentOutcome::Occluded) => {}
                        None => {
                            if !self.visibility.dxgi_occluded {
                                self.suspend_video_input();
                            }
                        }
                    }
                } else if !self.visibility.dxgi_occluded {
                    self.suspend_video_input();
                }
            } else if self.clear_stream_notice
                || self.needs_redraw
                || ((self.launcher_ui.show_overlay || self.stream_notice().is_some())
                    && self.last_hud_present.elapsed()
                        >= Duration::from_millis(
                            if self.hud_dirty || self.egui_ctx.has_requested_repaint() {
                                16
                            } else {
                                200
                            },
                        ))
            {
                let (hud_action, overlay_draw_data) =
                    if self.launcher_ui.show_overlay || self.stream_notice().is_some() {
                        self.build_hud_draw_data()
                    } else {
                        (LauncherAction::None, None)
                    };
                if handle_hud_action(self, hud_action) {
                    return;
                }

                let overlay_draw_data =
                    if self.launcher_ui.show_overlay || self.stream_notice().is_some() {
                        overlay_draw_data
                    } else {
                        None
                    };
                let redraw_res = self
                    .renderer
                    .as_mut()
                    .map(|d3d11| d3d11.redraw_last_frame());
                let redrew_video = matches!(redraw_res, Some(Ok(true)));
                if let Some(Err(e)) = redraw_res {
                    if self.handle_renderer_error("HUD redraw_last_frame", &e) {
                        return;
                    }
                } else if redrew_video && !self.draw_remote_cursor() {
                    return;
                }

                if self.renderer.is_some() {
                    let outcome = self.paint_egui_and_present(
                        screen_w,
                        screen_h,
                        overlay_draw_data,
                        "HUD idle",
                    );
                    if outcome == Some(crate::renderer::PresentOutcome::Presented) {
                        self.last_hud_present = Instant::now();
                        self.clear_stream_notice = false;
                    }
                    self.finish_video_present(if redrew_video { outcome } else { None });
                    match outcome {
                        Some(crate::renderer::PresentOutcome::Presented) => {
                            self.needs_redraw = false;
                        }
                        Some(crate::renderer::PresentOutcome::StillDrawing) => {
                            self.needs_redraw = true;
                            event_loop.set_control_flow(ControlFlow::WaitUntil(
                                Instant::now() + Duration::from_millis(4),
                            ));
                        }
                        Some(crate::renderer::PresentOutcome::Occluded) | None => {}
                    }
                }
            }

            // Статистика FPS
            if self.last_stats_instant.elapsed() >= Duration::from_secs(1) {
                self.last_fps = (self.frames_rendered as f64
                    / self.last_stats_instant.elapsed().as_secs_f64())
                .round() as u32;
                self.frames_rendered = 0;
                self.last_stats_instant = Instant::now();
                let rtt_ms = self.session.as_ref().map_or(0.0, |s| {
                    s.current_rtt_us.load(Ordering::Relaxed) as f32 / 1000.0
                });
                if let Some(ref window) = self.window {
                    window.set_title(&format!(
                        "Remote-Ward | {} FPS [FastSync] | RTT: {:.1} мс | Декод: {:.1} мс ({}: меню)",
                        self.last_fps, rtt_ms, self.last_decode_ms,
                        self.app_config.menu().label()
                    ));
                }
            }
        } else {
            if let Some(deadline) = self
                .launcher_next_draw
                .filter(|time| *time > Instant::now())
            {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                return;
            }
            let draw_started = Instant::now();
            let mut repaint_after = Duration::ZERO;

            if self.renderer.is_none() {
                self.try_recreate_renderer(false);
            }

            // Обновляем статус встроенного хост-сервера для отображения в UI
            self.update_host_info();
            if self.launcher_ui.active_tab == LauncherTab::Settings
                && self
                    .last_startup_refresh
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                self.refresh_startup();
            }

            let mut launcher_action = LauncherAction::None;
            let mut launcher_draw_data = None;

            if let (Some(ref window), Some(ref mut state)) =
                (&self.window, &mut self.egui_winit_state)
            {
                if self.launcher_ui.connecting_addr != self.connecting_target {
                    self.launcher_ui.connecting_addr = self.connecting_target.clone();
                }
                let raw_input = state.take_egui_input(window);
                let full_output = self.egui_ctx.run(raw_input, |ctx| {
                    launcher_action = self.launcher_ui.draw_launcher(ctx, &mut self.app_config);
                });
                if let Some(root) = full_output.viewport_output.get(&egui::ViewportId::ROOT) {
                    repaint_after = root.repaint_delay;
                }
                state.handle_platform_output(window, full_output.platform_output);
                launcher_draw_data = Some(EguiDrawData {
                    shapes: full_output.shapes,
                    textures_delta: full_output.textures_delta,
                    pixels_per_point: full_output.pixels_per_point,
                });
            }

            if !matches!(launcher_action, LauncherAction::None) {
                repaint_after = Duration::ZERO;
            }
            match launcher_action {
                LauncherAction::Connect(target_endpoint) => {
                    self.start_connection(target_endpoint);
                }
                LauncherAction::Retry => self.reconnect_manually(),
                LauncherAction::ToggleHostServer => self.toggle_host(),
                LauncherAction::Exit => self.request_exit(event_loop),
                LauncherAction::SetWindowsStartup(enabled) => {
                    self.launcher_ui.startup_error = windows_startup::set(enabled).err();
                    self.refresh_startup();
                }
                _ => {}
            }

            if let Some(ref mut d3d11) = self.renderer {
                // В лаунчере кадры синхронизируем с дисплеем. Стрим задаёт свой режим перед кадром.
                d3d11.set_fastsync_enabled(false);
                // Очистка SwapChain глубоким обсидиановым фоном #0c0a14
                d3d11.clear([0.047, 0.039, 0.078, 1.0]);
            }
            let outcome =
                self.paint_egui_and_present(screen_w, screen_h, launcher_draw_data, "launcher");
            if outcome == Some(crate::renderer::PresentOutcome::StillDrawing) {
                let deadline = draw_started + Duration::from_millis(4);
                self.launcher_next_draw = Some(deadline);
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            } else if outcome == Some(crate::renderer::PresentOutcome::Presented)
                && self.egui_ctx.input(launcher_scrolling)
            {
                let deadline = draw_started + Duration::from_millis(8);
                self.launcher_next_draw = Some(deadline);
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            } else {
                let delay = launcher_wait(self.connecting_target.is_some(), repaint_after);
                let deadline = draw_started + delay;
                self.launcher_next_draw = Some(deadline);
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
        }
    }
}

pub(super) fn client_event_loop<T: 'static>(
    builder: &mut winit::event_loop::EventLoopBuilder<T>,
) -> Result<EventLoop<T>, winit::error::EventLoopError> {
    use windows::Win32::UI::Input::{RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_REMOVE};

    let event_loop = builder.build()?;
    // winit registers both mouse and keyboard here. Raw keyboard registration
    // can stop WH_KEYBOARD_LL callbacks while our own window has focus.
    // Keep DeviceEvent::MouseMotion and the regular WindowEvent::KeyboardInput
    // fallback. Any future listen_device_events() call resets both registrations.
    let keyboard = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop
        usUsage: 0x06,     // Keyboard
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    // SAFETY: this process owns the registration. The single entry lives
    // through the synchronous call and RIDEV_REMOVE requires a null target.
    if let Err(error) =
        unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) }
    {
        tracing::warn!(%error, "Could not remove raw keyboard registration; system shortcuts may stay local");
    }
    Ok(event_loop)
}
