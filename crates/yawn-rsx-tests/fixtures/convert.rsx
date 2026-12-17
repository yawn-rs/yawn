// A prop in braces takes any value that converts to its type, unless the type depends on what the
// caller passes.
use std::rc::Rc;

pub struct Name(pub String);

impl From<&str> for Name {
    fn from(s: &str) -> Self {
        Name(s.to_string())
    }
}

component Sized(name: Name, width: Option<u32> = None, height: u32 = 0, onpick: Rc<dyn Fn(u32)>) {
    let size = format!("{}x{}", width.map_or("-".to_string(), |w| w.to_string()), height);
    <view>
        <p class="sized" data-name={name.0.clone()} on:click={{ let onpick = onpick.clone(); move || onpick(7) }}>"{size}"</p>
    </view>
}

component Echo<T: std::fmt::Display + Clone + 'static>(value: T, note: String = String::new()) {
    <view> <i class="echo">"{value}{note}"</i> </view>
}

component Converts() {
    let note = "!";
    <view>
        <div>
            <Sized name={"logo"} width={800} height={400} onpick={Rc::new(|_| {})} />
            <Sized name={"bare"} onpick={Rc::new(|_| {})} />
            <Echo value={5} note={note} />
            <Echo value={"x".to_string()} note={Default::default()} />
        </div>
    </view>
}
