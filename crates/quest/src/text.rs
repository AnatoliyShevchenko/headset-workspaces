//! The headset's system keyboard (Gboard etc.) as a keyboard for the
//! desktop: a small Java view (`TextInput.java`) gets the keyboard's edits
//! and calls `onEdit` here; [`Typist`] turns them into [`TextOp`]s.
//!
//! Keyboards compose words before committing them (the underlined word,
//! suggestions, voice input): the composing text is typed on the desktop
//! right away and corrected as it changes, so nothing waits for a space.

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

use android_activity::AndroidApp;
use headset_workspaces_protocol::{TextKey, TextOp};

type Res<T> = Result<T, String>;

/// One edit from the Java side.
#[derive(Debug)]
enum Edit {
    Commit(String),
    Composing(String),
    Finish,
    /// Characters before (> 0) / after (< 0) the cursor.
    Delete(i32),
    /// Android key code.
    Key(i32),
}

static EDITS: Mutex<Option<Sender<Edit>>> = Mutex::new(None);

const CLASS: &std::ffi::CStr = c"dev.headsetworkspaces.quest.TextInput";

extern "system" fn on_edit(
    env: *mut jni_sys::JNIEnv,
    _class: jni_sys::jclass,
    kind: jni_sys::jint,
    text: jni_sys::jstring,
    arg: jni_sys::jint,
) {
    let text = unsafe {
        let f = &**env;
        let chars = (f.GetStringUTFChars.unwrap())(env, text, std::ptr::null_mut());
        if chars.is_null() {
            return;
        }
        let s = std::ffi::CStr::from_ptr(chars)
            .to_string_lossy()
            .into_owned();
        (f.ReleaseStringUTFChars.unwrap())(env, text, chars);
        s
    };
    let edit = match kind {
        0 => Edit::Commit(text),
        1 => Edit::Composing(text),
        2 => Edit::Finish,
        3 => Edit::Delete(arg),
        4 => Edit::Key(arg),
        _ => return,
    };
    if let Some(tx) = EDITS.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tx.send(edit);
    }
}

/// Physical keyboard keys taken from Gboard's way (see `TextInput.java`).
static KEYS: Mutex<Option<Sender<(u32, bool)>>> = Mutex::new(None);

extern "system" fn on_key(
    _env: *mut jni_sys::JNIEnv,
    _class: jni_sys::jclass,
    scan: jni_sys::jint,
    pressed: jni_sys::jboolean,
) {
    if let Some(tx) = KEYS.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        let _ = tx.send((scan as u32, pressed != 0));
    }
}

pub struct Keyboard {
    /// Physical keys that reached the text field (Gboard open).
    keys: Receiver<(u32, bool)>,
    class: jni_sys::jclass,
    edits: Receiver<Edit>,
    typist: Typist,
    shown: bool,
}

impl Keyboard {
    /// Loads the Java class (from our APK) and registers `onEdit`.
    pub fn new(app: &AndroidApp, env: *mut jni_sys::JNIEnv) -> Res<Self> {
        // Local references made here are freed with the frame; the class
        // survives as a global reference.
        let class = unsafe {
            let f = &**env;
            if (f.PushLocalFrame.unwrap())(env, 16) != 0 {
                return Err("PushLocalFrame failed".into());
            }
            let r = load_class(app, env);
            (f.PopLocalFrame.unwrap())(env, std::ptr::null_mut());
            r?
        };
        let (tx, edits) = channel();
        *EDITS.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let (key_tx, keys) = channel();
        *KEYS.lock().unwrap_or_else(|e| e.into_inner()) = Some(key_tx);
        Ok(Self {
            keys,
            class,
            edits,
            typist: Typist::default(),
            shown: false,
        })
    }

    /// Physical keyboard keys taken before Gboard since the last call.
    pub fn poll_keys(&self) -> Vec<(u32, bool)> {
        self.keys.try_iter().collect()
    }

    /// A physical keyboard is connected (then the system keyboard doesn't
    /// open by itself).
    pub fn has_physical_keyboard(&self, env: *mut jni_sys::JNIEnv) -> bool {
        unsafe {
            let f = &**env;
            let m = (f.GetStaticMethodID.unwrap())(
                env,
                self.class,
                c"hasPhysicalKeyboard".as_ptr(),
                c"()Z".as_ptr(),
            );
            if m.is_null() {
                (f.ExceptionClear.unwrap())(env);
                return false;
            }
            let r = (f.CallStaticBooleanMethodA.unwrap())(env, self.class, m, std::ptr::null());
            if (f.ExceptionCheck.unwrap())(env) != 0 {
                (f.ExceptionClear.unwrap())(env);
                return false;
            }
            r != 0
        }
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// Shows or hides the system keyboard.
    pub fn set_shown(&mut self, app: &AndroidApp, env: *mut jni_sys::JNIEnv, show: bool) {
        let method = if show { c"show" } else { c"hide" };
        unsafe {
            let f = &**env;
            let m = (f.GetStaticMethodID.unwrap())(
                env,
                self.class,
                method.as_ptr(),
                c"(Landroid/app/Activity;)V".as_ptr(),
            );
            if m.is_null() {
                (f.ExceptionClear.unwrap())(env);
                log::warn!("TextInput.{method:?} not found");
                return;
            }
            let args = [jni_sys::jvalue {
                l: app.activity_as_ptr() as jni_sys::jobject,
            }];
            (f.CallStaticVoidMethodA.unwrap())(env, self.class, m, args.as_ptr());
            if (f.ExceptionCheck.unwrap())(env) != 0 {
                (f.ExceptionDescribe.unwrap())(env);
                (f.ExceptionClear.unwrap())(env);
            }
        }
        self.shown = show;
        self.typist = Typist::default();
    }

    /// What to type on the desktop since the last call.
    pub fn poll(&mut self) -> Vec<TextOp> {
        let mut ops = Vec::new();
        for e in self.edits.try_iter() {
            log::debug!("keyboard edit {e:?}");
            self.typist.apply(e, &mut ops);
        }
        ops
    }
}

/// Loads `TextInput` through the activity's class loader, registers
/// `onEdit`, and returns a global reference to the class.
unsafe fn load_class(app: &AndroidApp, env: *mut jni_sys::JNIEnv) -> Res<jni_sys::jclass> {
    let activity = app.activity_as_ptr() as jni_sys::jobject;
    unsafe {
        let f = &**env;
        // App classes aren't visible to FindClass on a native thread:
        // go through the activity's class loader.
        let act_class = (f.GetObjectClass.unwrap())(env, activity);
        let get_loader = (f.GetMethodID.unwrap())(
            env,
            act_class,
            c"getClassLoader".as_ptr(),
            c"()Ljava/lang/ClassLoader;".as_ptr(),
        );
        let loader = (f.CallObjectMethodA.unwrap())(env, activity, get_loader, std::ptr::null());
        let loader_class = (f.GetObjectClass.unwrap())(env, loader);
        let load = (f.GetMethodID.unwrap())(
            env,
            loader_class,
            c"loadClass".as_ptr(),
            c"(Ljava/lang/String;)Ljava/lang/Class;".as_ptr(),
        );
        let name = (f.NewStringUTF.unwrap())(env, CLASS.as_ptr());
        let args = [jni_sys::jvalue { l: name }];
        let class = (f.CallObjectMethodA.unwrap())(env, loader, load, args.as_ptr());
        if (f.ExceptionCheck.unwrap())(env) != 0 || class.is_null() {
            (f.ExceptionClear.unwrap())(env);
            return Err("TextInput class not found (classes.dex missing?)".into());
        }
        let methods = [
            jni_sys::JNINativeMethod {
                name: c"onEdit".as_ptr() as *mut _,
                signature: c"(ILjava/lang/String;I)V".as_ptr() as *mut _,
                fnPtr: on_edit as *mut std::ffi::c_void,
            },
            jni_sys::JNINativeMethod {
                name: c"onKey".as_ptr() as *mut _,
                signature: c"(IZ)V".as_ptr() as *mut _,
                fnPtr: on_key as *mut std::ffi::c_void,
            },
        ];
        if (f.RegisterNatives.unwrap())(env, class, methods.as_ptr(), 2) != 0 {
            (f.ExceptionClear.unwrap())(env);
            return Err("RegisterNatives(TextInput.onEdit) failed".into());
        }
        Ok((f.NewGlobalRef.unwrap())(env, class) as jni_sys::jclass)
    }
}

/// Mirrors the keyboard's edits on the desktop. `composing` is what of the
/// current word has been typed there already.
#[derive(Default)]
struct Typist {
    composing: String,
}

impl Typist {
    fn apply(&mut self, e: Edit, ops: &mut Vec<TextOp>) {
        match e {
            Edit::Composing(t) => self.replace(&t, ops),
            Edit::Commit(t) => {
                self.replace(&t, ops);
                self.composing.clear();
            }
            Edit::Finish => self.composing.clear(),
            Edit::Delete(n) if n > 0 => {
                self.composing.clear();
                ops.push(TextOp::Backspace(n as u32));
            }
            Edit::Delete(n) => ops.push(TextOp::Delete(n.unsigned_abs())),
            Edit::Key(code) => {
                self.composing.clear();
                if let Some(op) = key_op(code) {
                    ops.push(op);
                }
            }
        }
    }

    /// Turns the typed `composing` into `new` with as little as possible:
    /// keep the common prefix, erase the rest, type the difference.
    fn replace(&mut self, new: &str, ops: &mut Vec<TextOp>) {
        let common = self
            .composing
            .chars()
            .zip(new.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let erase = self.composing.chars().count() - common;
        if erase > 0 {
            ops.push(TextOp::Backspace(erase as u32));
        }
        let rest: String = new.chars().skip(common).collect();
        if !rest.is_empty() {
            ops.push(TextOp::Type(rest));
        }
        self.composing = new.to_owned();
    }
}

/// Android key codes the keyboard sends as keys.
fn key_op(code: i32) -> Option<TextOp> {
    Some(match code {
        67 => TextOp::Backspace(1),              // KEYCODE_DEL
        112 => TextOp::Delete(1),                // KEYCODE_FORWARD_DEL
        66 | 160 => TextOp::Key(TextKey::Enter), // ENTER, NUMPAD_ENTER
        61 => TextOp::Key(TextKey::Tab),
        111 => TextOp::Key(TextKey::Escape),
        21 => TextOp::Key(TextKey::Left),
        22 => TextOp::Key(TextKey::Right),
        19 => TextOp::Key(TextKey::Up),
        20 => TextOp::Key(TextKey::Down),
        122 => TextOp::Key(TextKey::Home),
        123 => TextOp::Key(TextKey::End),
        62 => TextOp::Type(" ".into()), // SPACE
        _ => return None,
    })
}
