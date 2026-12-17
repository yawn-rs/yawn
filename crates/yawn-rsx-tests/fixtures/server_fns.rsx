// Server functions next to a component that calls one.
use std::fmt::Write as _;

/// Adds on the server
#[post]
async fn add(a: i32, mut b: i32) -> i32 {
    b += a;
    b
}

#[get]
pub fn ping() {}

#[delete]
fn describe(words: Vec<String>, sep: char) -> Result<String, String> {
    if words.is_empty() {
        return Err("no words".into());
    }
    let mut out = String::new();
    for w in &words {
        let _ = write!(out, "{w}{sep}");
    }
    Ok(out)
}

/// How many headers the call came with
#[get(headers: yawn::server::axum::http::HeaderMap)]
fn header_count() -> usize {
    headers.len()
}

#[derive(yawn::bits::Bits, Clone, PartialEq, Debug)]
pub struct Account {
    pub id: u32,
    pub name: String,
}

#[post]
fn open_account(name: String) -> Account {
    Account { id: name.len() as u32, name }
}

#[get]
fn label(id: u32, prefix: String) -> String {
    format!("{prefix}{id}")
}

component Adder() {
    let total = signal(0);

    <view>
        <button on:click={move || yawn::task::spawn(add(total.get(), 1), move |r| total.set(r.unwrap_or(-1)))}>"{total}"</button>
    </view>
}

/// Markup the server renders and the client shows
#[get]
fn greeting(name: String) -> View {
    let shout = name.to_uppercase();
    let long = shout.len() > 3;
    <view>
        <p class="hello">
            "hi " {shout.clone()}
            if long {
                <b>"long"</b>
            }
        </p>
    </view>
}

#[get]
fn checked(name: String) -> Result<View, String> {
    if name.is_empty() {
        return Err("empty".into());
    }
    <view> <i>{name.clone()}</i> </view>
}

/// The same with the markup as `Html`, for a caller that wants the string
#[get]
fn greeting_html(name: String) -> Html {
    <view> <u>{name.clone()}</u> </view>
}
