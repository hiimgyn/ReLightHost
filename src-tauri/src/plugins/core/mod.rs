pub mod crash_protection;
pub mod fade;
pub mod transport;
pub mod instance;
pub mod scope;
pub mod scanner;
pub mod types;

/// Serialises every step that maps a plugin library and runs its entry code
/// (DLL load, `VSTPluginMain`, `clap_entry.init` + factory create, VST3
/// `GetPluginFactory` + `createInstance`) — across all formats and the
/// scanner. Plugin code *after* instance creation (VST3 `initialize()`,
/// CLAP `init`/`activate`) runs outside it, so parallel restore still
/// overlaps the slow part.
pub(crate) static LIBRARY_LOAD_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Loads a plugin library so that DLLs it depends on are found next to it
/// (`LOAD_WITH_ALTERED_SEARCH_PATH`, which needs an absolute path) — the
/// default search order only covers the app directory, system dirs and PATH.
pub(crate) fn load_plugin_library(path: &std::path::Path) -> Result<libloading::Library, libloading::Error> {
    #[cfg(target_os = "windows")]
    {
        use libloading::os::windows::{Library, LOAD_WITH_ALTERED_SEARCH_PATH};
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        unsafe { Library::load_with_flags(&abs, LOAD_WITH_ALTERED_SEARCH_PATH) }.map(Into::into)
    }
    #[cfg(not(target_os = "windows"))]
    unsafe {
        libloading::Library::new(path)
    }
}
