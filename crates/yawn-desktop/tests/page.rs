use blitz_dom::Document;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::task::{Context, Waker};
use std::time::{Duration, Instant};
use yawn::ui::{Component, View, rt, signal};
use yawn_desktop::YawnDocument;

struct Page;

impl Component for Page {
    fn render(self) -> View {
        let text = signal("start");
        yawn::task::spawn(
            async {
                yawn::task::sleep(20).await;
                tokio::spawn(async { "answer" }).await.unwrap()
            },
            move |answer| {
                text.set(answer);
                yawn::task::after(20, move || text.set("after"));
            },
        );
        let p = rt::element("p");
        rt::add(p, rt::dyn_child(move || text));
        p.into()
    }
}

fn text(page: &YawnDocument) -> String {
    page.inner().root_element().text_content()
}

#[test]
fn timers_and_futures_change_the_page_through_poll() {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let _inside = runtime.enter();
    let mut page = YawnDocument::new("", "", Page);
    page.inner_mut().set_viewport(Viewport::new(200, 200, 1.0, ColorScheme::Light));
    let mut seen = vec![text(&page)];
    let end = Instant::now() + Duration::from_secs(5);
    while seen.last().unwrap() != "after" && Instant::now() < end {
        let changed = page.poll(Some(Context::from_waker(Waker::noop())));
        let now = text(&page);
        if &now != seen.last().unwrap() {
            assert!(changed, "a change asks for a redraw");
            seen.push(now);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(seen, ["start", "answer", "after"]);
}
