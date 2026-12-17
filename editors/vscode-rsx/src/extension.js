const fs = require('node:fs');
const path = require('node:path');
const vscode = require('vscode');
const { LanguageClient, TransportKind } = require('vscode-languageclient/node');

let client;

function onPath(name) {
  const exts = process.platform === 'win32' ? ['.exe', '.cmd', '.bat', ''] : [''];
  for (const dir of (process.env.PATH || '').split(path.delimiter)) {
    for (const ext of exts) {
      const file = path.join(dir, name + ext);
      try {
        if (fs.statSync(file).isFile()) return file;
      } catch {}
    }
  }
  return undefined;
}

function serverCommand(config) {
  const set = config.get('server.path');
  if (set) return { command: set, args: config.get('server.args') ?? [] };
  const lsp = onPath('yawn-lsp');
  if (lsp) return { command: lsp, args: [] };
  const yawn = onPath('yawn');
  if (yawn) return { command: yawn, args: ['lsp'] };
  return undefined;
}

async function start(context) {
  const config = vscode.workspace.getConfiguration('yawn');
  const server = serverCommand(config);
  if (!server) {
    const choice = await vscode.window.showErrorMessage(
      'Yawn: `yawn` is not on PATH. Install it with `cargo install yawn-cli`, or set `yawn.server.path`.',
      'Open settings',
    );
    if (choice) vscode.commands.executeCommand('workbench.action.openSettings', 'yawn.server');
    return;
  }
  const env = { ...process.env };
  const rustAnalyzer = config.get('rustAnalyzer.path');
  if (rustAnalyzer) env.YAWN_RUST_ANALYZER = rustAnalyzer;
  const node = config.get('node.path');
  if (node) env.YAWN_NODE = node;
  const options = { env };
  client = new LanguageClient(
    'yawn',
    'Yawn',
    {
      run: { command: server.command, args: server.args, transport: TransportKind.stdio, options },
      debug: { command: server.command, args: server.args, transport: TransportKind.stdio, options },
    },
    {
      documentSelector: [{ scheme: 'file', language: 'rsx' }],
      synchronize: { fileEvents: vscode.workspace.createFileSystemWatcher('**/{*.rsx,Yawn.toml}') },
    },
  );
  context.subscriptions.push(client);
  await client.start();
}

async function activate(context) {
  context.subscriptions.push(
    vscode.commands.registerCommand('yawn.restartServer', async () => {
      if (client) await client.stop();
      client = undefined;
      await start(context);
    }),
    vscode.workspace.onDidChangeConfiguration(async (e) => {
      if (!e.affectsConfiguration('yawn.server') && !e.affectsConfiguration('yawn.rustAnalyzer') && !e.affectsConfiguration('yawn.node')) return;
      if (client) await client.stop();
      client = undefined;
      await start(context);
    }),
  );
  await start(context);
}

async function deactivate() {
  if (client) await client.stop();
}

module.exports = { activate, deactivate };
