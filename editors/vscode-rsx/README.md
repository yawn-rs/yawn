# Yawn RSX for VS Code

Support for Yawn `.rsx` files: syntax highlighting (Rust, the markup, CSS, SCSS, Sass and `js { }`
blocks) and the Yawn language server, which gives completion, hover, go to definition, references,
diagnostics, rename and formatting. Rust is answered by rust-analyzer behind a source map.

## Requirements
* `yawn` on PATH: `cargo install yawn-cli`. The extension starts `yawn lsp` (or `yawn-lsp`, if that
  is on PATH).
* `rust-analyzer` on PATH (`rustup component add rust-analyzer`) for Rust completion in `.rsx`.
* Node.js on PATH for HTML and CSS completion.
* Open the project once with `yawn dev` or `yawn rsx`, which write the generated modules in
  `.yawn/` that rust-analyzer reads.

## Settings
| setting | what |
|---|---|
| `yawn.server.path` | the server command; empty runs `yawn-lsp` if it is on PATH, otherwise `yawn lsp` |
| `yawn.server.args` | arguments for `yawn.server.path` |
| `yawn.rustAnalyzer.path` | the rust-analyzer binary (`YAWN_RUST_ANALYZER`) |
| `yawn.node.path` | the Node.js or Bun binary (`YAWN_NODE`) |
| `yawn.trace.server` | traces the messages to the server |

`Yawn: Restart Language Server` restarts it. The server writes `~/.cache/yawn-lsp/lsp.log`.

The Rust files of a Yawn project (for example `src/i18n.rs` next to `.rsx` files) are served by the
rust-analyzer extension of VS Code. If it cannot see the generated modules, point it at them with
`rust-analyzer.linkedProjects`: `["<project>/.yawn/Cargo.toml"]`.

## Build
```sh
npm install
npm test          # the grammar, on a sample with every block
npm run package   # yawn-rsx-<version>.vsix
code --install-extension yawn-rsx-0.1.0.vsix
```
