// What a caller writes on a component that isn't a prop reaches the component's `attrs`, which
// `{..attrs}` puts on an element.

/// `{..attrs}` written first still binds after `class`, so the caller's `attr:class` wins
component Button(label: String, attrs: Attrs = Attrs::default()) {
    <view> <button {..attrs} class="btn" type="button">"{label}"</button> </view>
}

/// Inside an `if` the element is built again on every flip, and binds `attrs` again
component Maybe(shown: Sig<bool>, attrs: Attrs = Attrs::default()) {
    <view>
        <div>
            if shown.get() { <span class="maybe" {..attrs.clone()}>"here"</span> }
        </div>
    </view>
}

thread_local! {
    pub static CLICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

component Forwards() {
    let busy = signal(false);
    let shown = signal(true);
    <view>
        <div>
            <Button label="Save" attr:type="submit" aria-busy={busy.get().to_string()} class:busy={busy.get()}
                on:click={move || { CLICKS.with(|c| c.set(c.get() + 1)); busy.set(true) }} />
            <Button label="Plain" />
            <Button label="Named" attr:class="named" data-id="7" attr:disabled />
            <Maybe shown={shown} data-n="1" on:click={move || shown.set(false)} />
            <button class="show" on:click={move || shown.set(true)}>"show"</button>
        </div>
    </view>
}
