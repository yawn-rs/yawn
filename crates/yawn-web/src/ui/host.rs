//! The window of a desktop application. The server renders a page once and forgets it; a window lives on, so it brings what the
//! browser would have: a clock and a loop that runs futures.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

pub type Task = Pin<Box<dyn Future<Output = ()>>>;

pub trait Host {
    /// Runs `task` on the thread of the window
    fn spawn(&self, task: Task);
    /// Ends after `ms` milliseconds
    fn sleep(&self, ms: u64) -> Task;
}

thread_local! {
    static HOST: RefCell<Option<Rc<dyn Host>>> = const { RefCell::new(None) };
}

/// Makes this thread the one of a desktop window; call it before mounting the application
pub fn install(host: Rc<dyn Host>) {
    HOST.with(|h| *h.borrow_mut() = Some(host));
}

pub(crate) fn current() -> Option<Rc<dyn Host>> {
    HOST.with(|h| h.borrow().clone())
}

/// Whether this code runs in the window of a desktop application
pub fn is_desktop() -> bool {
    HOST.with(|h| h.borrow().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Component, NodeId, Sig, View, mock, presence, rt, signal};
    use std::collections::VecDeque;
    use std::task::{Context, Poll, Waker};

    #[derive(Default)]
    struct Loop(RefCell<VecDeque<Task>>, RefCell<Vec<u64>>);

    impl Host for Loop {
        fn spawn(&self, task: Task) {
            self.0.borrow_mut().push_back(task);
        }
        fn sleep(&self, ms: u64) -> Task {
            self.1.borrow_mut().push(ms);
            Box::pin(std::future::ready(()))
        }
    }

    impl Loop {
        fn turn(&self) {
            let tasks = std::mem::take(&mut *self.0.borrow_mut());
            for mut task in tasks {
                if task.as_mut().poll(&mut Context::from_waker(Waker::noop())) == Poll::Pending {
                    self.0.borrow_mut().push_back(task);
                }
            }
        }
    }

    struct Page;

    impl Component for Page {
        fn render(self) -> View {
            let (late, answer, open): (Sig<u32>, Sig<u32>, Sig<bool>) =
                (signal(0), signal(0), signal(true));
            crate::task::after(20, move || late.set(1));
            crate::task::spawn(
                async {
                    crate::task::sleep(30).await;
                    7
                },
                move |n| answer.set(n),
            );
            let shown = presence(open, 40);
            let button = rt::element("button");
            rt::listen(button, "click", move || open.set(false));
            rt::add(
                button,
                rt::text_fmt(move || format!("{} {} {}", late.get(), answer.get(), shown.get())),
            );
            button.into()
        }
    }

    #[test]
    fn a_window_runs_what_the_server_leaves_out() {
        assert!(mock::mount(Page).html().contains("0 0 true"));
        let host = Rc::new(Loop::default());
        install(host.clone());
        let app = mock::mount(Page);
        assert!(app.html().contains("0 0 true"), "nothing runs while the page is being built");
        for _ in 0..3 {
            host.turn();
        }
        assert!(app.html().contains("1 7 true"), "{}", app.html());
        app.click(NodeId(1));
        for _ in 0..3 {
            host.turn();
        }
        assert!(app.html().contains("1 7 false"), "{}", app.html());
        assert_eq!(*host.1.borrow(), [20, 30, 40]);
        HOST.with(|h| *h.borrow_mut() = None);
    }
}
