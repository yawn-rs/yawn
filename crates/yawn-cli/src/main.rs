fn main() -> std::process::ExitCode {
    if let Some(code) = yawn_cli::dev::wasm_bindgen::child() {
        return code;
    }
    if let Some(code) = yawn_cli::dev::replay::shim() {
        return code;
    }
    if cfg!(target_os = "linux") && std::env::args_os().nth(1).is_some_and(|a| a == "dev") {
        unsafe { std::env::set_var("HUSS_EMIT_RELOCS", "1") };
    }
    yawn_cli::cli::run(std::env::args_os())
}
