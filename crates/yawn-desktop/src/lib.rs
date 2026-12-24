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

/// What the program carries besides its code. `yawn build` fills it in; under `yawn dev` the files are
/// read from the project.
pub struct Window {
    pub title: &'static str,
    /// Address (`/assets/logo.svg`) and content of every file
    pub files: &'static [(&'static str, &'static [u8])],
    /// Addresses of the stylesheets, in order
    pub styles: &'static [&'static str],
}

/// Opens a window with `root` in it and returns once it is closed
pub fn launch<C: Component>(window: Window, root: C) {
    let Window { title, files, styles } = window;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("yawn: no tokio runtime");
    let _inside = runtime.enter();
    let project = Files::from_env();
    let files = project.clone().unwrap_or(Files::Embedded { files, styles });
    let event_loop = create_default_event_loop();
    let (proxy, events) = BlitzShellProxy::new(event_loop.create_proxy());
    let loader = Arc::new(Loader {
        files: files.clone(),
        proxy: proxy.clone(),
        runtime: runtime.handle().clone(),
    });
    let document = YawnDocument::with_loader(title, &files.css(), Some(loader), root);
    if let Some(files) = project {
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
