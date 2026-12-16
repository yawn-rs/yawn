<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/logo-dark.svg">
    <img src="assets/logo/logo.svg" alt="Yawn" width="360">
  </picture>
</p>

<p align="center"><strong>A full-stack web framework for Rust: <code>.rsx</code> components, fine-grained reactivity, server-side rendering.</strong></p>

<p align="center">
  <img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue">
  <img alt="Status: early" src="https://img.shields.io/badge/status-early-orange">
</p>

<p align="center">
  <a href="examples/README.md">Examples</a> ·
  <a href="editors/README.md">Editors</a> ·
  <a href="bench/README.md">Benchmarks</a>
</p>

```rust
// src/counter.rsx
component Counter() {
    let count = signal(0i32);
    let double = memo(move || count.get() * 2);

    view {
        <button on:click={move || count.update(|c| *c += 1)}>"Clicked {count} times"</button>
        <p>"double = {double}"</p>
        if count.get() >= 10 { <p>"that's a lot"</p> }
    }
}
```

Components are written in `.rsx`: ordinary Rust next to declarative markup. The build step turns
them into plain Rust files you can read.

> **Early stage.** The core works, but APIs will change and a few pieces are still missing (see
> [Status](#status)).

## Quick start

You need Rust with the `wasm32-unknown-unknown` target. `yawn` uses the `wasm-bindgen` CLI on your
`PATH` when it matches the project, and otherwise downloads the matching release once into a cache.

```sh
rustup target add wasm32-unknown-unknown
cargo binstall yawn-cli                       # the `yawn` command; `cargo install yawn-cli` compiles it instead

yawn new my-app --tailwind
cd my-app
yawn dev                                      # http://127.0.0.1:3000
```

| command | does |
|---|---|
| `yawn dev` | builds the client and the server, serves, watches, reloads (`--port` picks the port) |
| `yawn build` | production build into `dist/`; run the binary from there (`--static` writes HTML for a static host into `dist/public`) |
| `yawn new <dir>` | creates a project (`--tailwind` turns Tailwind on); `yawn init` is the same command |
| `yawn upgrade` | installs the latest release of `yawn` (`--check` only says whether there is one) |
| `yawn rsx` | compiles the `.rsx` files and prints errors only |
| `yawn info` | shows the environment Yawn sees |

## Assets

`asset("icons/logo.webp")` names a file of `assets/` by its path below that directory. It is a
`yawn::assets::Asset`, which stands for the URL of the file wherever a string does (`src={asset("logo.png")}`,
`head::stylesheet(asset("main.scss"))`), and `yawn build` serves it under a name with the hash of its
content. `asset` is a `const fn`, so `const LOGO: Asset = asset("logo.png");` works. A path to a file that
does not exist is an error of `yawn rsx`, `yawn dev` and `yawn build`, with the closest name suggested,
and the language server completes the path. The path has to be a literal; to pick a file at run time,
match on the value and call `asset` with a literal in every arm. Plain strings such as
`"/assets/main.css"` keep working and are not checked.

A `.scss` file in `assets/` is compiled to the `.css` of the same name: `asset("main.scss")` is served
at `/assets/main.css`. A file whose name starts with `_` is a
partial for `@use` and is not served. `yawn dev` builds a stylesheet again when any `.scss` file
changes and swaps it in the open page.

Files that must keep their name and place (`robots.txt`, `favicon.ico`, `.well-known/`) go in `public/`.
They are served at `/` as they are, copied as they are into the output of `yawn build`, and never
get a hash. A route of the app wins over a file of `public/` with the same path, and a file of
`public/` wins over a page. `[dev] public` picks another directory.

`yawn build` says which files of `assets/` nothing in `src/`, a component library or `Yawn.toml`
refers to. A file counts as referred to by its URL, by the part of a URL before a `{`
(`"/assets/icons/{name}.png"` covers `icons/`), by an `asset("...")` call, or by a referred-to
stylesheet or script that mentions it. `[build] prune_assets = true` leaves the rest out of the output.

A project to read and run is in [`examples/`](examples/README.md).

## Performance

Measured on one machine (i5-12400F), reactivity only, on a 15-scenario suite: by geometric mean of
time ratios about 13x faster than `dioxus-signals 0.7.10` and about 6x faster than
`sycamore-reactive 0.9.4`. Memo and effect nodes use 3-5x less memory than in Dioxus (a bare signal
takes about 17% more). Method, caveats and every number are in [`bench/results.md`](bench/results.md).

## Status

| works | not yet |
|---|---|
| `.rsx` components (generic ones too, and passing `on:` and other attributes through with `{..attrs}`), signals, memos, effects, keyed lists, slots, prop defaults | `match`, `while` and `loop` in a view |
| SSR with hydration, head tags, data loading | CSS scoped to a component (`style { }` is global) |
| folder routing with layouts and params | a stable API |
| API routes in `src/api/`, server functions | |
| `yawn dev` with state kept across rebuilds, `yawn build`, Tailwind, hashed assets, Sass | |
| `asset("logo.png")` checked against the files of `assets/`, completed in the editor | |
| language server, tree-sitter grammar, Zed extension | |

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo clippy -p yawn-web --target wasm32-unknown-unknown     # the browser backend
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo run --release -p yawn-reactivity --example perf
```

```sh
cargo install --path crates/yawn-cli                         # the `yawn` command from this checkout
yawn new ../my-app --yawn-path ./crates/yawn-web              # a project that builds against it
```

A change to the reactivity API needs a semantics test in `crates/yawn-reactivity/tests/`.

To release, set the new version in `Cargo.toml` (`[workspace.package]` and the three entries of
`[workspace.dependencies]`), commit, tag `vX.Y.Z` and push the tag. The `release` workflow builds the
`yawn` binaries that `cargo binstall` downloads, attaches them to the GitHub release and publishes
the crates.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Issues and pull requests are welcome.

<a href="https://github.com/yawn-rs/yawn/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=yawn-rs/yawn&max=30&columns=10" />
</a>

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option. Unless you state otherwise, any contribution you submit for inclusion is dual
licensed as above, without any additional terms.

The logo combines the Fluent Emoji (MIT) and the Baloo 2 font (OFL); see
[`assets/logo/NOTICE`](assets/logo/NOTICE).
