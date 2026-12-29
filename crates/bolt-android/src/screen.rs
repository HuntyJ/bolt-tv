//! What Android shows besides the interface: a surface behind it, for decoders
//! to show the picture on, and the logo in front of it while the app starts.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use android_activity::AndroidApp;
use jni::objects::{JObject, JValue};
use jni::refs::Global;
use jni::{Env, JavaVM, jni_sig, jni_str};
use ndk::native_window::NativeWindow;

/// Left, top, width and height in pixels.
pub type Area = [i32; 4];

#[derive(Clone)]
pub struct Behind {
    app: AndroidApp,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// The `SurfaceView`.
    view: Option<Global<JObject<'static>>>,
    /// Where it has to go, until that is done.
    area: Option<Area>,
    /// The `ImageView` with the logo, while it is there.
    logo: Option<Global<JObject<'static>>>,
}

impl Behind {
    pub fn new(app: AndroidApp) -> Self {
        let behind = Self {
            app,
            state: Arc::default(),
        };
        behind.on_main_thread(|behind, env| {
            let activity = behind.activity(env)?;
            // Lets the interface be transparent.
            let window = env
                .call_method(
                    &activity,
                    jni_str!("getWindow"),
                    jni_sig!("()Landroid/view/Window;"),
                    &[],
                )?
                .l()?;
            const TRANSLUCENT: i32 = -3;
            env.call_method(
                &window,
                jni_str!("setFormat"),
                jni_sig!("(I)V"),
                &[JValue::Int(TRANSLUCENT)],
            )?;
            let view = env.new_object(
                jni_str!("android/view/SurfaceView"),
                jni_sig!("(Landroid/content/Context;)V"),
                &[JValue::Object(&activity)],
            )?;
            // Without this, Android leaves out the interface wherever the view
            // is, expecting nothing on top of it.
            env.call_method(
                &view,
                jni_str!("setWillNotDraw"),
                jni_sig!("(Z)V"),
                &[JValue::Bool(false)],
            )?;
            let area = behind.lock().area.take();
            let layout = layout(env, area)?;
            env.call_method(
                &activity,
                jni_str!("addContentView"),
                jni_sig!("(Landroid/view/View;Landroid/view/ViewGroup$LayoutParams;)V"),
                &[JValue::Object(&view), JValue::Object(&layout)],
            )?;
            behind.lock().view = Some(env.new_global_ref(&view)?);
            Ok(())
        });
        behind
    }

    /// Covers the window with the logo. Preparing to draw the interface takes a
    /// second or two on some televisions.
    pub fn show_logo(&self) {
        self.on_main_thread(|behind, env| {
            let activity = behind.activity(env)?;
            let density = behind.app.config().density().unwrap_or(160);
            let view = logo(env, &activity, density as i32)?;
            const TYPE_APPLICATION: i32 = 2;
            const NOT_FOCUSABLE: i32 = 0x8;
            const NOT_TOUCHABLE: i32 = 0x10;
            const FULLSCREEN: i32 = 0x400;
            const OPAQUE: i32 = -1;
            let layout = env.new_object(
                jni_str!("android/view/WindowManager$LayoutParams"),
                jni_sig!("(III)V"),
                &[
                    JValue::Int(TYPE_APPLICATION),
                    JValue::Int(NOT_FOCUSABLE | NOT_TOUCHABLE | FULLSCREEN),
                    JValue::Int(OPAQUE),
                ],
            )?;
            let windows = windows(env, &activity)?;
            env.call_method(
                &windows,
                jni_str!("addView"),
                jni_sig!("(Landroid/view/View;Landroid/view/ViewGroup$LayoutParams;)V"),
                &[JValue::Object(&view), JValue::Object(&layout)],
            )?;
            behind.lock().logo = Some(env.new_global_ref(&view)?);
            Ok(())
        });
    }

    /// Uncovers the interface.
    pub fn hide_logo(&self) {
        self.on_main_thread(|behind, env| {
            let Some(view) = behind.lock().logo.take() else {
                return Ok(());
            };
            let activity = behind.activity(env)?;
            let windows = windows(env, &activity)?;
            env.call_method(
                &windows,
                jni_str!("removeViewImmediate"),
                jni_sig!("(Landroid/view/View;)V"),
                &[JValue::Object(view.as_obj())],
            )?;
            Ok(())
        });
    }

    /// Moves the picture.
    pub fn place(&self, area: Area) {
        // Only the last of several moves matters.
        if self.lock().area.replace(area).is_some() {
            return;
        }
        self.on_main_thread(|behind, env| {
            let mut state = behind.lock();
            // Otherwise the view starts out there.
            let Some(view) = &state.view else {
                return Ok(());
            };
            let view = env.new_local_ref(view)?;
            let area = state.area.take();
            drop(state);
            let layout = layout(env, area)?;
            env.call_method(
                &view,
                jni_str!("setLayoutParams"),
                jni_sig!("(Landroid/view/ViewGroup$LayoutParams;)V"),
                &[JValue::Object(&layout)],
            )?;
            Ok(())
        });
    }

    /// What decoders can draw on, once Android has made it.
    pub fn window(&self) -> Option<NativeWindow> {
        let mut window = None;
        self.with_java(|env| {
            let view = match &self.lock().view {
                Some(view) => env.new_local_ref(view)?,
                None => return Ok(()),
            };
            let holder = env
                .call_method(
                    &view,
                    jni_str!("getHolder"),
                    jni_sig!("()Landroid/view/SurfaceHolder;"),
                    &[],
                )?
                .l()?;
            let surface = env
                .call_method(
                    &holder,
                    jni_str!("getSurface"),
                    jni_sig!("()Landroid/view/Surface;"),
                    &[],
                )?
                .l()?;
            let valid = env.call_method(&surface, jni_str!("isValid"), jni_sig!("()Z"), &[])?;
            if valid.z()? {
                // SAFETY: both pointers are valid during this call.
                window = unsafe {
                    NativeWindow::from_surface(env.get_raw().cast(), surface.as_raw().cast())
                };
            }
            Ok(())
        });
        window
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn activity<'a>(&self, env: &mut Env<'a>) -> jni::errors::Result<JObject<'a>> {
        let raw: jni::sys::jobject = self.app.activity_as_ptr().cast();
        // SAFETY: the activity stays valid as long as `app`.
        let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
        env.new_local_ref(activity.as_ref())
    }

    /// Views can only be changed on Android's main thread.
    fn on_main_thread(
        &self,
        work: impl FnOnce(&Self, &mut Env) -> jni::errors::Result<()> + Send + 'static,
    ) {
        let behind = self.clone();
        self.app.run_on_java_main_thread(Box::new(move || {
            behind.with_java(|env| work(&behind, env));
        }));
    }

    fn with_java(&self, work: impl FnOnce(&mut Env) -> jni::errors::Result<()>) {
        // SAFETY: Android keeps the virtual machine for the life of the process.
        let machine = unsafe { JavaVM::from_raw(self.app.vm_as_ptr().cast()) };
        if let Err(e) = machine.attach_current_thread(work) {
            eprintln!("Android did not do what it was asked: {e}");
        }
    }
}

/// What adds windows to the activity.
fn windows<'a>(env: &mut Env<'a>, activity: &JObject) -> jni::errors::Result<JObject<'a>> {
    env.call_method(
        activity,
        jni_str!("getWindowManager"),
        jni_sig!("()Landroid/view/WindowManager;"),
        &[],
    )?
    .l()
}

/// An `ImageView` of the logo, on the colour of the page for connecting. The
/// density is in dots per inch.
fn logo<'a>(
    env: &mut Env<'a>,
    activity: &JObject,
    density: i32,
) -> jni::errors::Result<JObject<'a>> {
    const BACKGROUND: i32 = 0xff0b_0e14_u32 as i32;
    let resources = env
        .call_method(
            activity,
            jni_str!("getResources"),
            jni_sig!("()Landroid/content/res/Resources;"),
            &[],
        )?
        .l()?;
    let package = env
        .call_method(
            activity,
            jni_str!("getPackageName"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;
    let name = env.new_string("logo")?;
    let kind = env.new_string("drawable")?;
    let id = env
        .call_method(
            &resources,
            jni_str!("getIdentifier"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"),
            &[
                JValue::Object(&name),
                JValue::Object(&kind),
                JValue::Object(&package),
            ],
        )?
        .i()?;
    let view = env.new_object(
        jni_str!("android/widget/ImageView"),
        jni_sig!("(Landroid/content/Context;)V"),
        &[JValue::Object(activity)],
    )?;
    env.call_method(
        &view,
        jni_str!("setImageResource"),
        jni_sig!("(I)V"),
        &[JValue::Int(id)],
    )?;
    env.call_method(
        &view,
        jni_str!("setBackgroundColor"),
        jni_sig!("(I)V"),
        &[JValue::Int(BACKGROUND)],
    )?;
    let margin = JValue::Int(130 * density / 160);
    env.call_method(
        &view,
        jni_str!("setPadding"),
        jni_sig!("(IIII)V"),
        &[margin, margin, margin, margin],
    )?;
    Ok(view)
}

/// Without an area, the view takes the whole window.
fn layout<'a>(env: &mut Env<'a>, area: Option<Area>) -> jni::errors::Result<JObject<'a>> {
    const MATCH_PARENT: i32 = -1;
    const TOP_LEFT: i32 = 0x33;
    let [left, top, width, height] = area.unwrap_or([0, 0, MATCH_PARENT, MATCH_PARENT]);
    let layout = env.new_object(
        jni_str!("android/widget/FrameLayout$LayoutParams"),
        jni_sig!("(III)V"),
        &[
            JValue::Int(width),
            JValue::Int(height),
            JValue::Int(TOP_LEFT),
        ],
    )?;
    env.call_method(
        &layout,
        jni_str!("setMargins"),
        jni_sig!("(IIII)V"),
        &[
            JValue::Int(left),
            JValue::Int(top),
            JValue::Int(0),
            JValue::Int(0),
        ],
    )?;
    Ok(layout)
}
