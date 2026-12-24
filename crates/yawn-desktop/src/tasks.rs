use futures_util::stream::{FuturesUnordered, StreamExt};
use std::cell::RefCell;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;
use yawn::ui::host::{Host, Task};

/// The futures of the page. They run on the thread of the window, between its events.
#[derive(Default)]
pub(crate) struct Tasks {
    new: RefCell<Vec<Task>>,
    running: RefCell<FuturesUnordered<Task>>,
}

impl Tasks {
    pub fn add(&self, task: Task) {
        self.new.borrow_mut().push(task);
    }

    pub fn run(&self, cx: &mut Context<'_>) {
        let mut running = self.running.borrow_mut();
        loop {
            // a task that is polled may start another
            running.extend(self.new.borrow_mut().drain(..));
            match running.poll_next_unpin(cx) {
                Poll::Ready(Some(())) => {}
                _ if self.new.borrow().is_empty() => return,
                _ => {}
            }
        }
    }
}

pub(crate) struct Window(pub Rc<Tasks>);

impl Host for Window {
    fn spawn(&self, task: Task) {
        self.0.add(task);
    }

    fn sleep(&self, ms: u64) -> Task {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }
}
