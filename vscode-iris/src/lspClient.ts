import * as vscode from 'vscode';
import * as path from 'path';
import {
    LanguageClient,
    LanguageClientOptions,
    ServerOptions,
    TransportKind,
    State,
} from 'vscode-languageclient/node';
import { updateStatusBar, clearVersionCache } from './statusBar';
import {
    probeIrisExe, diagnoseCandidates, resetIrisExeCache, serverBinaryFor, consumeFallbackNotice, noCompilerFound,
} from './irisExe';

export let client: LanguageClient | undefined;
let files: vscode.FileSystemWatcher | undefined;
let lifecycle = Promise.resolve();
let manuallyStopped = false;

// Activation, saved settings and Cargo rebuilds can overlap. Never let an
// older stop dispose a newer client, or leave two servers watching one tree.
function enqueue(action: () => Promise<void>): Promise<void> {
    const next = lifecycle.then(action);
    lifecycle = next.catch(() => undefined);
    return next;
}

async function disposeClient(): Promise<void> {
    const previous = client;
    client = undefined;
    files?.dispose();
    files = undefined;
    await previous?.dispose();
}

/** Shows the source of a standard module, which exists only inside the compiler. */
export const libraryProvider: vscode.TextDocumentContentProvider = {
    async provideTextDocumentContent(uri, token) {
        const module = path.posix.basename(uri.path, '.iris');
        const answer = await client?.sendRequest<{ text?: string | null }>('iris/librarySource', { module }, token);
        return answer?.text ?? '// The language server has no source for std.' + module + '.\n// Start it with "IRIS: Restart Language Server" and open the definition again.\n';
    },
};

export function shutdownLsp(): Promise<void> {
    manuallyStopped = true;
    return enqueue(disposeClient);
}

/**
 * Report an executable that cannot launch.
 *
 * Without this the language client reports only "server exited with code 1",
 * then gives up after five restarts — which is indistinguishable from a bug in
 * the server itself. A binary that fails to load is by far the more common
 * cause, so name it explicitly and say what to do about it.
 */
async function reportBrokenExe(
    exe: string,
    reason: string,
    serverOutputChannel: vscode.OutputChannel
): Promise<void> {
    serverOutputChannel.appendLine(`IRIS: '${exe}' cannot be launched — ${reason}`);
    serverOutputChannel.appendLine('');
    serverOutputChannel.appendLine('Candidates considered:');
    for (const line of diagnoseCandidates()) {
        serverOutputChannel.appendLine(line);
    }
    serverOutputChannel.appendLine('');
    serverOutputChannel.appendLine(
        'Fix: run the command "IRIS: Install IRIS", or set iris.executablePath to a compiler that runs.'
    );

    if (noCompilerFound()) {
        const answer = await vscode.window.showInformationMessage(
            'IRIS is not installed yet. Without the compiler there are colours, but no errors, no suggestions and nothing runs.',
            'Install IRIS',
            'I Have It Already...',
        );
        if (answer === 'Install IRIS') {
            void vscode.commands.executeCommand('iris.install');
        } else if (answer) {
            void vscode.commands.executeCommand('iris.selectExecutable');
        }
        return;
    }

    const choice = await vscode.window.showErrorMessage(
        `IRIS language server did not start: ${reason}`,
        'Install IRIS',
        'Auto-Detect / Browse...',
        'Show Details',
    );
    if (choice === 'Install IRIS') {
        void vscode.commands.executeCommand('iris.install');
    } else if (choice === 'Auto-Detect / Browse...') {
        vscode.commands.executeCommand('iris.selectExecutable');
    } else if (choice === 'Show Details') {
        serverOutputChannel.show();
    }
}

async function start(
    getIrisExe: () => string,
    serverOutputChannel: vscode.OutputChannel
): Promise<void> {
    const exe = getIrisExe();
    const fallback = consumeFallbackNotice();
    if (fallback) {
        serverOutputChannel.appendLine(`IRIS: ${fallback}`);
    }

    // Preflight: confirm the binary runs before handing it to the language
    // client, so a load failure is reported as such instead of as five opaque
    // server crashes.
    const probe = probeIrisExe(exe);
    if (!probe.ok) {
        updateStatusBar('error', getIrisExe);
        void reportBrokenExe(exe, probe.detail, serverOutputChannel);
        return;
    }
    const serverExe = serverBinaryFor(exe);
    serverOutputChannel.appendLine(
        serverExe === exe
            ? `IRIS: using ${exe} (${probe.detail})`
            : `IRIS: using ${exe} (${probe.detail}), served from ${serverExe}`
    );

    const cfg = vscode.workspace.getConfiguration('iris');
    const serverOptions: ServerOptions = {
        command: serverExe,
        args: ['lsp'],
        transport: TransportKind.stdio,
    };
    files = vscode.workspace.createFileSystemWatcher('**/*.iris');
    const clientOptions: LanguageClientOptions = {
        documentSelector: [{ scheme: 'file', language: 'iris' }],
        synchronize: {
            fileEvents: files,
        },
        outputChannel: serverOutputChannel,
        initializationOptions: {
            inlayHintsEnabled: cfg.get<boolean>('inlayHints.enabled', true),
            inlayHintsTypeHints: cfg.get<boolean>('inlayHints.typeHints', true),
            formatIndentSize: cfg.get<number>('format.indentSize', 4),
            formatMaxLineWidth: cfg.get<number>('format.maxLineWidth', 100),
            maxNumberOfProblems: cfg.get<number>('maxNumberOfProblems', 100),
            strictEffects: cfg.get<boolean>('strictEffects', false),
        },
    };

    client = new LanguageClient('iris', 'IRIS Language Server', serverOptions, clientOptions);

    client.onDidChangeState(e => {
        if (e.newState === State.Running) {
            updateStatusBar('running', getIrisExe);
        } else if (e.newState === State.Stopped) {
            updateStatusBar('stopped', getIrisExe);
        } else {
            updateStatusBar('starting', getIrisExe);
        }
    });

    try {
        await client.start();
    } catch (err) {
        await disposeClient();
        updateStatusBar('error', getIrisExe);
        serverOutputChannel.appendLine(
            `IRIS: language server start failed using '${exe}': ${(err as Error)?.message ?? err}`
        );
        void vscode.window.showErrorMessage(
            `IRIS: Could not start language server using '${exe}'.`,
            'Show Details',
            'Open Settings',
            'Retry',
        ).then(choice => {
            if (choice === 'Show Details') {
                serverOutputChannel.show();
            } else if (choice === 'Open Settings') {
                void vscode.commands.executeCommand('workbench.action.openSettings', 'iris.executablePath');
            } else if (choice === 'Retry') {
                void restartLsp(getIrisExe, serverOutputChannel);
            }
        });
    }
}

export function startLspClient(getIrisExe: () => string, output: vscode.OutputChannel): Promise<void> {
    manuallyStopped = false;
    return enqueue(async () => {
        if (!client) { await start(getIrisExe, output); }
    });
}

export function restartLsp(
    getIrisExe: () => string,
    output: vscode.OutputChannel,
    automatic = false,
): Promise<void> {
    if (!automatic) { manuallyStopped = false; }
    return enqueue(async () => {
        clearVersionCache();
        resetIrisExeCache();
        if (automatic && manuallyStopped) {
            updateStatusBar('stopped', getIrisExe);
            return;
        }
        updateStatusBar('starting', getIrisExe);
        await disposeClient();
        await start(getIrisExe, output);
        if (client && !automatic) {
            void vscode.window.showInformationMessage('IRIS language server restarted.');
        }
    });
}

export async function stopLsp(getIrisExe: () => string): Promise<void> {
    await shutdownLsp();
    updateStatusBar('stopped', getIrisExe);
    void vscode.window.showInformationMessage('IRIS language server stopped.');
}
