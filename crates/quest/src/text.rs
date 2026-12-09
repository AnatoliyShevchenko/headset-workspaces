//! The headset's system keyboard (Gboard etc.) as a keyboard for the
//! desktop: a small Java view (`TextInput.java`) gets the keyboard's edits
//! and calls `onEdit` here; [`Typist`] turns them into [`TextOp`]s.
//!
//! Keyboards compose words before committing them (the underlined word,
//! suggestions, voice input): the composing text goes to the server as a
//! preedit right away, so nothing waits for a space.

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

use android_activity::AndroidApp;
use headset_workspaces_protocol::{TextKey, TextOp};

type Res<T> = Result<T, String>;

/// One edit from the Java side.
#[derive(Debug)]
enum Edit {
    /// The field's copy after an edit: text before the cursor, and where
    /// (UTF-16 index) its composing part starts, -1 if none.
    Snapshot(String, i32),
    /// The copy was shortened (old text dropped): same text, new base.
    Rebase(String),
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
        4 => Edit::Key(arg),
        5 => Edit::Snapshot(text, arg),
        6 => Edit::Rebase(text),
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
    /// Ops made outside `poll` (keyboard hidden mid-word).
    pending: Vec<TextOp>,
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
            pending: Vec::new(),
            shown: false,
        })
    }

    /// Physical keyboard keys taken before Gboard since the last call.
    pub fn poll_keys(&self) -> Vec<(u32, bool)> {
        self.keys.try_iter().collect()
    }

    /// The keyboard is on screen: as the system reports it, else as we
    /// last set it.
    pub fn is_shown(&self, env: *mut jni_sys::JNIEnv) -> bool {
        let state = unsafe {
            let f = &**env;
            let m = (f.GetStaticMethodID.unwrap())(
                env,
                self.class,
                c"imeState".as_ptr(),
                c"()I".as_ptr(),
            );
            if m.is_null() {
                (f.ExceptionClear.unwrap())(env);
                -1
            } else {
                let r = (f.CallStaticIntMethodA.unwrap())(env, self.class, m, std::ptr::null());
                if (f.ExceptionCheck.unwrap())(env) != 0 {
                    (f.ExceptionClear.unwrap())(env);
                    -1
                } else {
                    r
                }
            }
        };
        match state {
            0 => false,
            1 => true,
            _ => self.shown,
        }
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
        // A word still being composed stays on the desktop as it is.
        self.typist.settle(&mut self.pending);
        // The field starts with an empty copy again (restartInput).
        self.typist = Typist::default();
    }

    /// What to type on the desktop since the last call.
    pub fn poll(&mut self) -> Vec<TextOp> {
        let mut ops = std::mem::take(&mut self.pending);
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
/// Edits → ops: each snapshot of the field's copy is compared with the
/// last one. The committed part's difference is erased and typed on the
/// desktop; the composing part goes as a preedit (the server shows it in
/// the app's field or types it, see its `textroute`).
#[derive(Default)]
struct Typist {
    /// Committed text before the cursor, as the desktop has it.
    committed: String,
    /// The composing word, as last sent.
    composing: String,
}

impl Typist {
    fn apply(&mut self, e: Edit, ops: &mut Vec<TextOp>) {
        match e {
            Edit::Snapshot(text, start) => {
                let (committed, composing) = split_utf16(&text, start);
                self.update(committed, composing, ops);
            }
            Edit::Rebase(text) => {
                self.committed = text;
                self.composing.clear();
            }
            Edit::Key(code) => {
                self.settle(ops);
                if let Some(op) = key_op(code) {
                    ops.push(op);
                }
                if code == 66 {
                    self.committed.clear(); // the copy starts over too
                }
            }
        }
    }

    fn update(&mut self, committed: String, composing: String, ops: &mut Vec<TextOp>) {
        if committed != self.committed {
            let common = common_prefix(&self.committed, &committed);
            let erase = self.committed.chars().count() - common;
            if erase > 0 {
                // The preedit sits after the committed text: away first.
                if !self.composing.is_empty() {
                    ops.push(TextOp::Preedit(String::new()));
                    self.composing.clear();
                }
                let gone: String = self.committed.chars().skip(common).collect();
                debug_assert_eq!(gone.chars().count(), erase);
                ops.push(TextOp::Erase(gone));
            }
            let rest: String = committed.chars().skip(common).collect();
            if !rest.is_empty() {
                // Replaces the preedit, if any (usually it is the word).
                ops.push(TextOp::Commit(rest));
                self.composing.clear();
            }
            self.committed = committed;
        }
        if composing != self.composing {
            ops.push(TextOp::Preedit(composing.clone()));
            self.composing = composing;
        }
    }

    /// The word being composed stays as it is.
    fn settle(&mut self, ops: &mut Vec<TextOp>) {
        if !self.composing.is_empty() {
            let word = std::mem::take(&mut self.composing);
            self.committed.push_str(&word);
            ops.push(TextOp::Commit(word));
        }
    }
}

/// Splits at a UTF-16 index (Java's); out of range: all committed.
fn split_utf16(text: &str, start: i32) -> (String, String) {
    let units: Vec<u16> = text.encode_utf16().collect();
    match usize::try_from(start) {
        Ok(i) if i <= units.len() => (
            String::from_utf16_lossy(&units[..i]),
            String::from_utf16_lossy(&units[i..]),
        ),
        _ => (text.to_owned(), String::new()),
    }
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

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
