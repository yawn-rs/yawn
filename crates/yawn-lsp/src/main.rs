fn main() {
    if let Err(e) = yawn_lsp::server::run() {
        eprintln!("yawn-lsp: {e}");
        std::process::exit(1);
    }
}
