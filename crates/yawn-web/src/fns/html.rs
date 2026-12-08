//! Markup a server function returns: the server renders a component to HTML, the client puts the
//! HTML into the page with [`Fragment`](crate::ui::Fragment). The markup is inert (no event
//! handlers or signals reach the browser), which suits content that only has to be shown.

use yawn_bits::Bits;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub struct Html(pub String);

impl Bits for Html {
    const SCHEMA: u64 = <String as Bits>::SCHEMA ^ 0x68746d6c;

    fn put(&self, w: &mut Vec<u8>) {
        self.0.put(w);
    }

    fn get(r: &mut yawn_bits::Reader) -> Self {
        Html(String::get(r))
    }
}

impl Html {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Renders the markup `build` makes: the `view { .. }` that ends a server function
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render_with(build: impl FnOnce() -> crate::ui::View + 'static) -> Html {
        struct Built<F>(F);
        impl<F: FnOnce() -> crate::ui::View> crate::ui::Component for Built<F> {
            fn render(self) -> crate::ui::View {
                (self.0)()
            }
        }
        Html::render(Built(build))
    }

    /// Renders `root` the way the server renders a page, for a server function to return
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render<C: crate::ui::Component>(root: C) -> Html {
        Html(crate::ui::ssr::render_fragment(root))
    }
}
