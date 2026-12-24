//! Runs a Yawn application in a native window. [Blitz](https://blitz.is) lays the page out and draws it; there is no browser
//! and no JavaScript.

mod backend;
mod document;
mod files;
mod tasks;

pub use document::YawnDocument;

use anyrender_vello::VelloWindowRenderer;
use blitz_shell::{BlitzApplication, BlitzShellProxy, WindowConfig, create_default_event_loop};
use files::{Files, Loader};
use std::sync::Arc;
use tokio::sync::mpsc;
use winit_core::window::WindowAttributes;
use yawn::ui::Component;

/// Opens a window with `root` in it and returns once it is closed. Under `yawn dev` the stylesheets
/// come from the project instead of `css`.
pub fn launch<C: Component>(title: &str, css: &str, root: C) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("yawn: no tokio runtime");
    let _inside = runtime.enter();
    let files = Files::from_env();
    let event_loop = create_default_event_loop();
    let (proxy, events) = BlitzShellProxy::new(event_loop.create_proxy());
    let loader = Arc::new(Loader {
        files: files.clone(),
        proxy: proxy.clone(),
        runtime: runtime.handle().clone(),
    });
    let css = files.as_ref().map_or_else(|| css.to_string(), Files::css);
    let document = YawnDocument::with_loader(title, &css, Some(loader), root);
    if let Some(files) = files {
        document.follow_css(dev_stylesheets(files));
    }
    let window = WindowConfig::with_attributes(
        Box::new(document),
        VelloWindowRenderer::new(),
        WindowAttributes::default().with_title(title),
    );
    let mut app = BlitzApplication::new(proxy, events);
    app.add_window(window);
    event_loop.run_app(Box::new(app)).expect("yawn: the window could not be opened");
}

/// `yawn dev` writes `css` when a stylesheet changed, and closes the pipe when it wants the window gone
fn dev_stylesheets(files: Files) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if line == "css" && tx.send(files.css()).is_err() {
                return;
            }
        }
        std::process::exit(0);
    });
    rx
}
