//! The headset microphone (TZ M7): AAudio capture, 48 kHz mono s16, cut
//! into 10 ms chunks for the network thread. The voice-communication
//! preset turns on the platform's echo cancellation / noise suppression.

use std::ptr;

use android_activity::AndroidApp;
use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioFormat, AudioInputPreset, AudioPerformanceMode,
    AudioSharingMode, AudioStream, AudioStreamBuilder,
};
use tokio::sync::mpsc::UnboundedSender;

/// 10 ms of s16 mono at 48 kHz.
pub const CHUNK_BYTES: usize = 960;
const PERMISSION: &std::ffi::CStr = c"android.permission.RECORD_AUDIO";

type Res<T> = Result<T, String>;

pub struct Mic {
    stream: AudioStream,
}

impl Mic {
    /// Starts capturing; every 10 ms chunk goes to `chunks`.
    pub fn start(chunks: UnboundedSender<Vec<u8>>) -> Res<Self> {
        let mut pending: Vec<u8> = Vec::with_capacity(CHUNK_BYTES * 4);
        let stream = AudioStreamBuilder::new()
            .map_err(|e| format!("AAudio builder: {e:?}"))?
            .direction(AudioDirection::Input)
            .sample_rate(48_000)
            .channel_count(1)
            .format(AudioFormat::PCM_I16)
            .performance_mode(AudioPerformanceMode::LowLatency)
            .sharing_mode(AudioSharingMode::Shared)
            .input_preset(AudioInputPreset::VoiceCommunication)
            .data_callback(Box::new(move |_, data, frames| {
                // SAFETY: AAudio hands us `frames` i16 mono samples.
                let bytes =
                    unsafe { std::slice::from_raw_parts(data as *const u8, frames as usize * 2) };
                pending.extend_from_slice(bytes);
                while pending.len() >= CHUNK_BYTES {
                    let chunk: Vec<u8> = pending.drain(..CHUNK_BYTES).collect();
                    if chunks.send(chunk).is_err() {
                        return AudioCallbackResult::Stop;
                    }
                }
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(|_, e| log::warn!("mic stream error: {e:?}")))
            .open_stream()
            .map_err(|e| format!("open mic stream: {e:?}"))?;
        stream
            .request_start()
            .map_err(|e| format!("start mic stream: {e:?}"))?;
        log::info!(
            "mic on: {} Hz, {} ch, {:?}",
            stream.sample_rate(),
            stream.channel_count(),
            stream.format()
        );
        Ok(Self { stream })
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        let _ = self.stream.request_stop();
        log::info!("mic off");
    }
}

/// Whether RECORD_AUDIO is granted; if not and `request`, asks for it (the
/// system dialog shows up; the answer arrives later: check again).
pub fn has_permission(app: &AndroidApp, env: *mut jni_sys::JNIEnv, request: bool) -> Res<bool> {
    // Called every second while waiting: the main thread never returns to
    // Java, so local references must be freed here (a frame frees them all).
    unsafe {
        let f = &**env;
        if (f.PushLocalFrame.unwrap())(env, 16) != 0 {
            return Err("PushLocalFrame failed".into());
        }
        let r = check_permission(app, env, request);
        (f.PopLocalFrame.unwrap())(env, ptr::null_mut());
        r
    }
}

unsafe fn check_permission(
    app: &AndroidApp,
    env: *mut jni_sys::JNIEnv,
    request: bool,
) -> Res<bool> {
    let activity = app.activity_as_ptr() as jni_sys::jobject;
    unsafe {
        let f = &**env;
        let class = (f.GetObjectClass.unwrap())(env, activity);
        let check = (f.GetMethodID.unwrap())(
            env,
            class,
            c"checkSelfPermission".as_ptr(),
            c"(Ljava/lang/String;)I".as_ptr(),
        );
        if check.is_null() {
            return Err("checkSelfPermission not found".into());
        }
        let name = (f.NewStringUTF.unwrap())(env, PERMISSION.as_ptr());
        let args = [jni_sys::jvalue { l: name }];
        let granted = (f.CallIntMethodA.unwrap())(env, activity, check, args.as_ptr()) == 0;
        if !granted && request {
            let request = (f.GetMethodID.unwrap())(
                env,
                class,
                c"requestPermissions".as_ptr(),
                c"([Ljava/lang/String;I)V".as_ptr(),
            );
            if request.is_null() {
                return Err("requestPermissions not found".into());
            }
            let string_class = (f.FindClass.unwrap())(env, c"java/lang/String".as_ptr());
            let array = (f.NewObjectArray.unwrap())(env, 1, string_class, ptr::null_mut());
            (f.SetObjectArrayElement.unwrap())(env, array, 0, name);
            let args = [jni_sys::jvalue { l: array }, jni_sys::jvalue { i: 1 }];
            (f.CallVoidMethodA.unwrap())(env, activity, request, args.as_ptr());
            log::info!("asked for the microphone permission");
        }
        if (f.ExceptionCheck.unwrap())(env) != 0 {
            (f.ExceptionClear.unwrap())(env);
            return Err("Java exception while checking the permission".into());
        }
        Ok(granted)
    }
}
