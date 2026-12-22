fn main() {
  // __try/__except shim around plugin process() calls (MSVC only; other
  // targets run the call unguarded — see plugins::core::crash_protection).
  println!("cargo:rerun-if-changed=src/plugins/core/seh_guard.c");
  if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
    cc::Build::new().file("src/plugins/core/seh_guard.c").compile("relight_seh_guard");
  }
  tauri_build::build()
}
