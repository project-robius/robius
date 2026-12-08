extern crate dirs_sys;

use std::path::PathBuf;

use jni::{
    errors::Result as JniResult,
    objects::{JObject, JString},
    JNIEnv,
};
use BaseDirs;
use ProjectDirs;
use UserDirs;

pub fn base_dirs() -> Option<BaseDirs> {
    todo!()
}

pub fn user_dirs() -> Option<UserDirs> {
    todo!()
}

pub fn project_dirs_from_path(project_path: PathBuf) -> Option<ProjectDirs> {
    robius_android_env::with_application_context(|env, context| {
        let cache_dir = get_path_from_fn(env, context, "getCacheDir")?;
        let config_dir = get_path_from_fn(env, context, "getFilesDir")?;
        let config_local_dir = config_dir.clone();
        let data_dir = config_dir.clone();
        let data_local_dir = config_dir.clone();
        let preference_dir = config_dir.clone();

        Some(ProjectDirs {
            project_path,
            cache_dir,
            config_dir,
            config_local_dir,
            data_dir,
            data_local_dir,
            preference_dir,
            runtime_dir: None,
            state_dir: None,
        })
    })
    .ok()
    .flatten()
}

fn get_path_from_fn(env: &mut JNIEnv, context: &JObject, fn_name: &'static str) -> Option<PathBuf> {
    // A pending exception is the caller's, and we can't make JNI calls on top of it.
    if env.exception_check().unwrap_or(true) {
        return None;
    }
    let path = env.with_local_frame(16, |env| -> JniResult<String> {
        let file = env.call_method(context, fn_name, "()Ljava/io/File;", &[])?.l()?;
        let path = env.call_method(&file, "getAbsolutePath", "()Ljava/lang/String;", &[])?.l()?;
        Ok(env.get_string(&JString::from(path))?.into())
    });
    // Any exception now is ours, so we log it and clear it for this thread's next JNI call.
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
    path.ok().map(PathBuf::from)
}

pub fn project_dirs_from(
    _qualifier: &str,
    _organization: &str,
    _application: &str,
) -> Option<ProjectDirs> {
    ProjectDirs::from_path(PathBuf::new())
}
