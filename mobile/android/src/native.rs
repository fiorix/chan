//! JNI ownership and Java UI dispatch. Only global references cross threads.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

use crate::dispatch::CallDeadline;

pub(crate) const NATIVE_WAIT: Duration = Duration::from_secs(5);
type UiJob = Box<dyn FnOnce(&mut JNIEnv<'_>) + Send>;
type StorageJob = Box<dyn FnOnce(&Native) + Send>;

pub(crate) struct Native {
    vm: JavaVM,
    context: GlobalRef,
    bridge: GlobalRef,
    keystore: GlobalRef,
    next_id: AtomicI64,
    ui_jobs: Mutex<HashMap<i64, UiJob>>,
    storage: mpsc::SyncSender<StorageJob>,
}

/// Clear Java exceptions without formatting them: platform messages can contain credentials.
pub(crate) fn checked<T>(
    env: &mut JNIEnv<'_>,
    result: jni::errors::Result<T>,
) -> Result<T, String> {
    result.map_err(|_| {
        let _ = env.exception_clear();
        "Android native operation failed".to_string()
    })
}

pub(crate) fn string(env: &mut JNIEnv<'_>, value: JObject<'_>) -> Result<Option<String>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let value = JString::from(value);
    let result = env.get_string(&value);
    checked(env, result).map(|value| Some(value.into()))
}

impl Native {
    pub(crate) fn new() -> Result<Arc<Self>, String> {
        let android = ndk_context::android_context();
        // SAFETY: tao initializes ndk-context with the process VM and application context.
        // This borrowed context is not deleted; retained objects get their own GlobalRef.
        let vm = unsafe { JavaVM::from_raw(android.vm().cast()) }
            .map_err(|_| "Android VM is unavailable")?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|_| "Cannot attach Android thread")?;
        let application_context = unsafe { JObject::from_raw(android.context().cast()) };
        let result = env.call_method(
            &application_context,
            "getApplicationContext",
            "()Landroid/content/Context;",
            &[],
        );
        let context = checked(&mut env, result)?
            .l()
            .map_err(|_| "No Android context")?;
        let result = env.call_method(&context, "getFilesDir", "()Ljava/io/File;", &[]);
        let files = checked(&mut env, result)?
            .l()
            .map_err(|_| "No Android files directory")?;
        let result = env.call_method(files, "getAbsolutePath", "()Ljava/lang/String;", &[]);
        let path = checked(&mut env, result)?
            .l()
            .map_err(|_| "No Android files path")?;
        let path = string(&mut env, path)?.ok_or("No Android files path")?;
        chan_workspace::paths::set_app_data_dir(path.into())
            .map_err(|_| "Android application directory was already initialized")?;

        // Attached Rust threads cannot FindClass in the application's loader.
        let result = env.call_method(
            &application_context,
            "getClassLoader",
            "()Ljava/lang/ClassLoader;",
            &[],
        );
        let loader = checked(&mut env, result)?
            .l()
            .map_err(|_| "No application class loader")?;
        let mut load = |name: &str| -> Result<GlobalRef, String> {
            let name = env
                .new_string(name)
                .map_err(|_| "Cannot name native class")?;
            let result = env.call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[(&name).into()],
            );
            let class = checked(&mut env, result)?
                .l()
                .map_err(|_| "No native class")?;
            env.new_global_ref(class)
                .map_err(|_| "Cannot retain native class".into())
        };
        let bridge = load("app.chan.android.ChanAndroidBridge")?;
        let keystore = load("app.chan.android.ChanKeystore")?;
        let context = env
            .new_global_ref(context)
            .map_err(|_| "Cannot retain application context")?;
        drop(env);
        let (storage, jobs) = mpsc::sync_channel::<StorageJob>(8);
        let native = Arc::new(Self {
            vm,
            context,
            bridge,
            keystore,
            next_id: AtomicI64::new(1),
            ui_jobs: Mutex::new(HashMap::new()),
            storage,
        });
        let worker = Arc::clone(&native);
        std::thread::Builder::new()
            .name("chan-keystore".into())
            .spawn(move || {
                // Serialize even timed-out operations, so a late store cannot race a later clear.
                while let Ok(job) = jobs.recv() {
                    job(&worker);
                }
            })
            .map_err(|_| "Cannot start Android credential worker")?;
        Ok(native)
    }

    pub(crate) fn id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn with_env<T>(
        &self,
        run: impl FnOnce(&mut JNIEnv<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut env = self
            .vm
            .attach_current_thread()
            .map_err(|_| "Cannot attach Android thread")?;
        let result = env.with_local_frame(32, |env| Ok::<_, jni::errors::Error>(run(env)));
        let result = checked(&mut env, result)?;
        if result.is_err() {
            let _ = env.exception_clear();
        }
        result
    }

    pub(crate) fn bridge(
        &self,
        env: &mut JNIEnv<'_>,
        name: &str,
        sig: &str,
        args: &[JValue<'_, '_>],
    ) -> Result<Option<String>, String> {
        let class: &JClass<'_> = self.bridge.as_obj().into();
        let result = env.call_static_method(class, name, sig, args);
        let result = checked(env, result)?;
        if sig.ends_with("Ljava/lang/String;") {
            string(env, result.l().map_err(|_| "Invalid native result")?)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn post(
        &self,
        run: impl FnOnce(&mut JNIEnv<'_>) + Send + 'static,
    ) -> Result<(), String> {
        let id = self.id();
        self.ui_jobs
            .lock()
            .map_err(|_| "Android UI dispatcher is unavailable")?
            .insert(id, Box::new(run));
        let result = self.with_env(|env| self.bridge(env, "dispatch", "(J)V", &[JValue::Long(id)]));
        if let Err(error) = result {
            if let Ok(mut jobs) = self.ui_jobs.lock() {
                jobs.remove(&id);
            }
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn run_ui(&self, env: &mut JNIEnv<'_>, id: i64) {
        let job = match self.ui_jobs.lock() {
            Ok(mut jobs) => jobs.remove(&id),
            Err(_) => return,
        };
        if let Some(job) = job {
            job(env);
            // Allocation errors also leave pending Java exceptions.
            let _ = env.exception_clear();
        }
    }

    pub(crate) fn on_ui<T: Send + 'static>(
        self: &Arc<Self>,
        run: impl FnOnce(&Native, &mut JNIEnv<'_>, &CallDeadline) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let (send, recv) = mpsc::sync_channel(1);
        let native = Arc::clone(self);
        let call = Arc::new(CallDeadline::new(NATIVE_WAIT));
        let queued = Arc::clone(&call);
        self.post(move |env| {
            if queued.start() {
                let _ = send.send(run(&native, env, &queued));
            }
        })?;
        let result = recv.recv_timeout(call.remaining());
        if result.is_err() {
            // Compete with queue admission, rather than relying on two independent timers.
            call.cancel();
        }
        result.map_err(|_| "Android UI operation timed out")?
    }

    pub(crate) fn credential(
        self: &Arc<Self>,
        method: &'static str,
        account: String,
        value: Option<String>,
    ) -> Result<Option<String>, String> {
        let (send, recv) = mpsc::sync_channel(1);
        let deadline = std::time::Instant::now() + NATIVE_WAIT;
        self.storage
            .try_send(Box::new(move |native| {
                // A queued clear must still remove a store that completed after its timeout.
                if method != "clear" && std::time::Instant::now() >= deadline {
                    return;
                }
                let result = native.with_env(|env| {
                    let account = env
                        .new_string(account)
                        .map_err(|_| "Cannot encode credential account")?;
                    let mut args = vec![JValue::Object(native.context.as_obj()), (&account).into()];
                    let value = value
                        .map(|v| env.new_string(v))
                        .transpose()
                        .map_err(|_| "Cannot encode credential")?;
                    if let Some(value) = &value {
                        args.push(value.into());
                    }
                    let sig = match method {
                        "load" => "(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;",
                        "store" => {
                            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V"
                        }
                        _ => "(Landroid/content/Context;Ljava/lang/String;)V",
                    };
                    let class: &JClass<'_> = native.keystore.as_obj().into();
                    let result = env.call_static_method(class, method, sig, &args);
                    let result = checked(env, result)?;
                    if method == "load" {
                        string(env, result.l().map_err(|_| "Invalid credential result")?)
                    } else {
                        Ok(None)
                    }
                });
                let _ = send.send(result);
            }))
            .map_err(|_| "Android credential worker is busy")?;
        recv.recv_timeout(NATIVE_WAIT)
            .map_err(|_| "Android credential operation timed out")?
    }
}
