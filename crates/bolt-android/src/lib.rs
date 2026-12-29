//! Runs Bolt TV on Android: gives the interface a window, and passes on what
//! remote controls, keyboards and fingers do.
#![cfg(target_os = "android")]

mod screen;

use std::cell::{Cell, RefCell};
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use android_activity::input::{InputEvent, KeyAction, KeyMapChar, Keycode, MotionAction};
use android_activity::{AndroidApp, AndroidAppWaker, InputStatus, MainEvent, PollEvent};
use bolt_media::gpu::{Screen, on_picture, set_screen};
use i_slint_core::graphics::wgpu_30::SurfaceTarget;
use i_slint_renderer_femtovg::wgpu::WGPUBackend;
use i_slint_renderer_femtovg::{FemtoVGRenderer, FemtoVGRendererExt};
use ndk::configuration::UiModeType;
use ndk::native_window::NativeWindow;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WindowHandle,
};
use slint::platform::{
    EventLoopProxy, Key, Platform, PointerEventButton, Renderer, WindowAdapter, WindowEvent,
};
use slint::{EventLoopError, LogicalPosition, PhysicalSize, PlatformError, SharedString, Window};

use screen::Behind;

#[unsafe(no_mangle)]
fn android_main(app: AndroidApp) {
    if let Some(folder) = app.internal_data_path() {
        bolt_app::set_folder(folder);
    }
    bolt_app::set_television(app.config().ui_mode_type() == UiModeType::Television);
    set_screen(Screen::Coming);
    let behind = Behind::new(app.clone());
    behind.show_logo();
    // The interface may take seconds longer than the picture.
    on_picture({
        let behind = behind.clone();
        move || behind.hide_logo()
    });
    let window = AndroidWindow::new(app.clone(), behind.clone());
    let scale = Rc::downgrade(&window);
    bolt_app::on_video_moved(move |area| {
        if let Some(window) = scale.upgrade() {
            let scale = window.window.scale_factor();
            behind.place(area.map(|length| (length * scale).round() as i32));
        }
    });
    let platform = AndroidPlatform {
        window,
        jobs: Jobs::default(),
        app,
    };
    let result = slint::platform::set_platform(Box::new(platform))
        .map_err(Into::into)
        .and_then(|()| bolt_app::run());
    if let Err(e) = result {
        eprintln!("Bolt TV stopped: {e}");
    }
    // Android may keep the process and start another activity in it, but the
    // interface can only be set up once.
    std::process::exit(0);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Work from other threads for the interface thread. Nothing means to quit.
type Jobs = Arc<Mutex<Vec<Option<Box<dyn FnOnce() + Send>>>>>;

struct AndroidPlatform {
    app: AndroidApp,
    window: Rc<AndroidWindow>,
    jobs: Jobs,
}

impl Platform for AndroidPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let mut pages = 0u32;
        loop {
            let mut timeout = slint::platform::duration_until_next_timer_update();
            if self.window.redraw.get() && self.window.visible.get() {
                timeout = Some(Duration::ZERO);
            } else if self.window.window.has_active_animations() {
                let frame = Duration::from_millis(10);
                timeout = Some(timeout.map_or(frame, |t| t.min(frame)));
            }
            if self.window.logo.get().is_some() {
                let soon = Duration::from_millis(100);
                timeout = Some(timeout.map_or(soon, |t| t.min(soon)));
            }
            let mut result = Ok(ControlFlow::Continue(()));
            self.app.poll_events(timeout, |event| {
                if let PollEvent::Main(event) = event {
                    result = self.window.handle(&event);
                }
            });
            if result?.is_break() {
                return Ok(());
            }
            slint::platform::update_timers_and_animations();
            let jobs =
                std::mem::take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner));
            for job in jobs {
                match job {
                    Some(job) => job(),
                    None => return Ok(()),
                }
            }
            if self.window.visible.get() && self.window.redraw.take() {
                let ready = !bolt_app::is_starting();
                self.window.renderer.render()?;
                pages = pages.saturating_add(ready.into());
            }
            self.window.uncover(pages);
        }
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy {
            jobs: self.jobs.clone(),
            waker: self.app.create_waker(),
        }))
    }
}

struct Proxy {
    jobs: Jobs,
    waker: AndroidAppWaker,
}

impl Proxy {
    fn push(&self, job: Option<Box<dyn FnOnce() + Send>>) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job);
        self.waker.wake();
    }
}

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        self.push(None);
        Ok(())
    }

    fn invoke_from_event_loop(&self, job: Box<dyn FnOnce() + Send>) -> Result<(), EventLoopError> {
        self.push(Some(job));
        Ok(())
    }
}

struct AndroidWindow {
    app: AndroidApp,
    window: Window,
    renderer: FemtoVGRenderer<WGPUBackend>,
    size: Cell<PhysicalSize>,
    /// Whether there is something to draw on. Not while in the background.
    visible: Cell<bool>,
    redraw: Cell<bool>,
    behind: Behind,
    /// Counts how often the window has come and gone.
    visits: Arc<Mutex<u32>>,
    /// When the logo was put in front, while it is there.
    logo: Cell<Option<Instant>>,
    /// The finger that acts as the pointer.
    finger: Cell<Option<i32>>,
    /// Text of the keys held down, for when they are released.
    held: RefCell<Vec<(Keycode, SharedString)>>,
}

impl WindowAdapter for AndroidWindow {
    fn window(&self) -> &Window {
        &self.window
    }

    fn size(&self) -> PhysicalSize {
        self.size.get()
    }

    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }

    fn request_redraw(&self) {
        self.redraw.set(true);
    }
}

impl AndroidWindow {
    fn new(app: AndroidApp, behind: Behind) -> Rc<Self> {
        Rc::<Self>::new_cyclic(|this| Self {
            app,
            window: Window::new(this.clone()),
            renderer: FemtoVGRenderer::new_suspended(),
            size: Cell::default(),
            visible: Cell::new(false),
            redraw: Cell::new(true),
            behind,
            visits: Arc::default(),
            logo: Cell::new(Some(Instant::now())),
            finger: Cell::new(None),
            held: RefCell::default(),
        })
    }

    /// Passes the surface for the picture on once it exists. Not on this thread,
    /// which may be busy for seconds with preparing to draw the interface.
    fn pass_screen(&self) {
        const STEP: Duration = Duration::from_millis(20);
        let visit = {
            let mut visits = lock(&self.visits);
            *visits += 1;
            *visits
        };
        let (behind, visits) = (self.behind.clone(), self.visits.clone());
        std::thread::spawn(move || {
            loop {
                let screen = behind.window();
                let visits = lock(&visits);
                if *visits != visit {
                    return; // The window has gone in the meantime.
                }
                if let Some(screen) = screen {
                    set_screen(Screen::Here(screen));
                    return;
                }
                drop(visits);
                std::thread::sleep(STEP);
            }
        });
    }

    /// Takes the logo away once something worth seeing has been drawn this many
    /// times. If that takes too long, the page for connecting has to do.
    fn uncover(&self, pages: u32) {
        const PATIENCE: Duration = Duration::from_secs(4);
        let Some(since) = self.logo.get() else {
            return;
        };
        match pages {
            0 if since.elapsed() > PATIENCE => bolt_app::uncover(),
            0 => {}
            // The first drawing after a change of page may still be empty.
            1 => self.redraw.set(true),
            _ => {
                self.logo.set(None);
                self.behind.hide_logo();
                bolt_app::uncover();
            }
        }
    }

    fn handle(&self, event: &MainEvent) -> Result<ControlFlow<()>, PlatformError> {
        match event {
            MainEvent::InitWindow { .. } => self.open()?,
            MainEvent::TerminateWindow { .. } => {
                // The surface must be gone when this returns.
                self.visible.set(false);
                {
                    let mut visits = lock(&self.visits);
                    *visits += 1;
                    set_screen(Screen::Coming);
                }
                bolt_app::set_shown(false);
                self.renderer.clear_graphics_context()?;
            }
            MainEvent::WindowResized { .. }
            | MainEvent::ContentRectChanged { .. }
            | MainEvent::ConfigChanged { .. } => self.fit()?,
            MainEvent::RedrawNeeded { .. } => self.redraw.set(true),
            MainEvent::GainedFocus => self.dispatch(WindowEvent::WindowActiveChanged(true))?,
            MainEvent::LostFocus => self.dispatch(WindowEvent::WindowActiveChanged(false))?,
            MainEvent::InputAvailable => self.read_input()?,
            MainEvent::Destroy => return Ok(ControlFlow::Break(())),
            _ => {}
        }
        Ok(ControlFlow::Continue(()))
    }

    fn dispatch(&self, event: WindowEvent) -> Result<(), PlatformError> {
        self.window.dispatch_event_with_result(event).map(|_| ())
    }

    fn open(&self) -> Result<(), PlatformError> {
        let Some(native) = self.app.native_window() else {
            return Ok(());
        };
        let size = i_slint_core::api::PhysicalSize::new(
            native.width().max(1) as u32,
            native.height().max(1) as u32,
        );
        self.renderer
            .set_surface(
                SurfaceTarget::WindowHandle(Box::new(Handle(native))),
                size,
                None,
                true,
            )
            .map_err(|e| PlatformError::Other(e.to_string()))?;
        self.visible.set(true);
        self.pass_screen();
        bolt_app::set_shown(true);
        self.fit()
    }

    /// Tells the interface how much room it has.
    fn fit(&self) -> Result<(), PlatformError> {
        let Some(native) = self.app.native_window() else {
            return Ok(());
        };
        // Android counts 160 dots per inch as unscaled.
        let density = self.app.config().density().unwrap_or(160);
        let scale_factor = density as f32 / 160.0;
        let size = PhysicalSize::new(native.width().max(1) as u32, native.height().max(1) as u32);
        self.size.set(size);
        self.dispatch(WindowEvent::ScaleFactorChanged { scale_factor })?;
        self.dispatch(WindowEvent::Resized {
            size: size.to_logical(scale_factor),
        })?;
        self.redraw.set(true);
        Ok(())
    }

    fn read_input(&self) -> Result<(), PlatformError> {
        let mut events = self
            .app
            .input_events_iter()
            .map_err(|e| PlatformError::Other(e.to_string()))?;
        let mut result = Ok(());
        while result.is_ok()
            && events.next(|event| match event {
                InputEvent::KeyEvent(key) => {
                    let code = key.key_code();
                    let Some(event) = self.key_event(key) else {
                        return InputStatus::Unhandled;
                    };
                    result = self.dispatch(event);
                    if is_volume(code) {
                        InputStatus::Unhandled
                    } else {
                        InputStatus::Handled
                    }
                }
                InputEvent::MotionEvent(motion) => {
                    let Some(event) = self.pointer_event(motion) else {
                        return InputStatus::Unhandled;
                    };
                    let released = matches!(event, WindowEvent::PointerReleased { .. });
                    result = self.dispatch(event);
                    if released && result.is_ok() {
                        // A finger that is gone does not hover.
                        result = self.dispatch(WindowEvent::PointerExited);
                    }
                    InputStatus::Handled
                }
                _ => InputStatus::Unhandled,
            })
        {}
        result
    }

    fn key_event(&self, key: &android_activity::input::KeyEvent) -> Option<WindowEvent> {
        let code = key.key_code();
        let mut held = self.held.borrow_mut();
        match key.action() {
            KeyAction::Down => {
                let text = special_key(code).or_else(|| self.character(key))?;
                if key.repeat_count() > 0 {
                    return Some(WindowEvent::KeyPressRepeated { text });
                }
                held.push((code, text.clone()));
                Some(WindowEvent::KeyPressed { text })
            }
            KeyAction::Up => {
                let place = held.iter().position(|(held, _)| *held == code)?;
                let (_, text) = held.swap_remove(place);
                Some(WindowEvent::KeyReleased { text })
            }
            _ => None,
        }
    }

    /// What a letter, digit or sign on the keyboard writes.
    fn character(&self, key: &android_activity::input::KeyEvent) -> Option<SharedString> {
        let map = self.app.device_key_character_map(key.device_id()).ok()?;
        match map.get(key.key_code(), key.meta_state()).ok()? {
            KeyMapChar::Unicode(character) => Some(character.into()),
            _ => None,
        }
    }

    fn pointer_event(&self, motion: &android_activity::input::MotionEvent) -> Option<WindowEvent> {
        let button = PointerEventButton::Left;
        let scale = self.window.scale_factor();
        let place = |index: usize| {
            let pointer = motion.pointer_at_index(index);
            LogicalPosition::new(pointer.x() / scale, pointer.y() / scale)
        };
        let index = motion.pointer_index();
        match motion.action() {
            MotionAction::Down => {
                self.finger
                    .set(Some(motion.pointer_at_index(index).pointer_id()));
                Some(WindowEvent::PointerPressed {
                    position: place(index),
                    button,
                })
            }
            MotionAction::Move => {
                let finger = self.finger.get()?;
                let index = motion.pointers().position(|p| p.pointer_id() == finger)?;
                Some(WindowEvent::PointerMoved {
                    position: place(index),
                })
            }
            MotionAction::Up | MotionAction::PointerUp
                if self.finger.get() == Some(motion.pointer_at_index(index).pointer_id()) =>
            {
                self.finger.set(None);
                Some(WindowEvent::PointerReleased {
                    position: place(index),
                    button,
                })
            }
            MotionAction::Cancel => {
                self.finger.set(None);
                Some(WindowEvent::PointerExited)
            }
            _ => None,
        }
    }
}

/// The system changes the volume.
fn is_volume(code: Keycode) -> bool {
    matches!(
        code,
        Keycode::VolumeUp | Keycode::VolumeDown | Keycode::VolumeMute
    )
}

/// Keys of remote controls, and those of keyboards that write nothing.
fn special_key(code: Keycode) -> Option<SharedString> {
    let key = match code {
        Keycode::DpadUp => Key::UpArrow,
        Keycode::DpadDown => Key::DownArrow,
        Keycode::DpadLeft => Key::LeftArrow,
        Keycode::DpadRight => Key::RightArrow,
        Keycode::DpadCenter | Keycode::Enter | Keycode::NumpadEnter => Key::Return,
        Keycode::Back | Keycode::Escape => Key::Escape,
        Keycode::Del => Key::Backspace,
        Keycode::ForwardDel => Key::Delete,
        Keycode::Tab => Key::Tab,
        Keycode::PageUp | Keycode::ChannelUp | Keycode::MediaRewind => Key::PageUp,
        Keycode::PageDown | Keycode::ChannelDown | Keycode::MediaFastForward => Key::PageDown,
        Keycode::MoveHome => Key::Home,
        Keycode::MoveEnd => Key::End,
        // Some televisions keep this button to themselves.
        Keycode::Menu => Key::Menu,
        // The letters that do the same on a keyboard.
        Keycode::Guide => return Some("g".into()),
        Keycode::Settings => return Some("s".into()),
        _ => return None,
    };
    Some(key.into())
}

/// Lets the renderer draw on Android's window.
struct Handle(NativeWindow);

impl HasWindowHandle for Handle {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.0.window_handle()
    }
}

impl HasDisplayHandle for Handle {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::android())
    }
}
