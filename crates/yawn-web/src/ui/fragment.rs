use super::{Component, View, rt};
use crate::fns::Html;

/// Markup a server function returned, put into the page as it is
pub struct Fragment {
    pub html: Html,
}

impl Component for Fragment {
    fn render(self) -> View {
        let d = rt::element("div");
        rt::bind_attr(d, "style", || "display:contents");
        let html = self.html.0;
        rt::bind_prop(d, "innerHTML", move || html.clone());
        d.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Component, mock, rt};

    struct Card;
    impl Component for Card {
        fn render(self) -> View {
            let p = rt::element("p");
            rt::add(p, rt::text("a <b>"));
            p.into()
        }
    }

    #[test]
    fn markup_rendered_by_the_server_is_shown_by_the_client() {
        let html = Html::render(Card);
        assert_eq!(html.as_str(), "<p>a &lt;b&gt;</p>");
        let page = mock::mount(Fragment { html });
        assert_eq!(page.html(), "<div style=\"display:contents\"><p>a &lt;b&gt;</p></div>");
    }

    struct Page(Html);
    impl Component for Page {
        fn render(self) -> View {
            let main = rt::element("main");
            let html = self.0;
            rt::add(main, rt::dyn_child(move || html.clone()));
            main.into()
        }
    }

    #[test]
    fn html_is_a_child_of_a_view() {
        let page = mock::mount(Page(Html("<b>x</b>".into())));
        assert_eq!(page.html(), "<main><div style=\"display:contents\"><b>x</b></div></main>");
    }

    #[test]
    fn html_travels_as_bits() {
        use yawn_bits::Bits;
        let mut w = Vec::new();
        Html("<i>x</i>".into()).put(&mut w);
        let mut r = yawn_bits::Reader::new(&w);
        assert_eq!(Html::get(&mut r), Html("<i>x</i>".into()));
    }
}
