#[get]
pub async fn machine() -> String {
    format!("{} on {}", std::env::consts::OS, std::env::consts::ARCH)
}

component App() {
    let count = signal(0);
    let name = signal(String::new());
    let rows = signal(Vec::<u32>::new());
    let about = signal(String::new());
    let waiting = signal(false);

    let ask = move || {
        waiting.set(true);
        yawn::task::spawn(
            async {
                yawn::task::sleep(600).await;
                machine().await
            },
            move |answer| {
                waiting.set(false);
                about.set(answer.unwrap_or_else(|e| e.to_string()));
                yawn::task::after(3000, move || about.set(String::new()));
            },
        );
    };

    <view>
        <main class="page">
            <section class="card">
                <p class="count">{count}</p>
                <div class="row">
                    <button class="btn" on:click={move || count.update(|n| *n -= 1)}>"−"</button>
                    <button class="btn primary" on:click={move || count.update(|n| *n += 1)}>"+"</button>
                </div>
            </section>
            <section class="card">
                <input class="field" placeholder="Your name" on:input={move |e: Event| name.set(e.value)} />
                <p class="hello">"Hello, " {name} "!"</p>
            </section>
            <section class="card row">
                <img class="logo" src="/assets/logo.svg" alt="" />
                <button class="btn" on:click={ask}>"Where does this run?"</button>
                <span class="about">{if waiting.get() { "Asking".to_string() } else { about.get() }}</span>
            </section>
            <section class="card">
                <div class="row">
                    <button class="btn primary" on:click={move || rows.set((0..10_000).collect())}>"10 000 rows"</button>
                    <button class="btn" on:click={move || rows.update(|r| r.reverse())}>"Reverse"</button>
                    <button class="btn" on:click={move || rows.set(Vec::new())}>"Clear"</button>
                </div>
                <ul class="list">
                    for n in rows.get() key *n {
                        <li class="item"><b>"Row "</b><span>{n}</span></li>
                    }
                </ul>
            </section>
        </main>
    </view>
}
