import * as vscode from 'vscode';
import { initStatusBar, updateStatusBar, showServerMenu } from './statusBar';
import { startLspClient, restartLsp, stopLsp, shutdownLsp, client, libraryProvider } from './lspClient';
import * as fs from 'fs';
import {
    getIrisExe,
    resetIrisExeCache,
    diagnoseCandidates,
    allWorkspaceBuilds,
    selectIrisExecutable,
    probeIrisExe,
    resolveConfiguredPath,
    isWorkspaceBuild,
} from './irisExe';
import {
    runIrisFile,
    namedTestArgs,
    runInTerminalWithInput,
    openRepl,
    showEmit,
    showEmitPick,
    showFullVersion,
    explainErrorCode,
    checkFormatting,
    runFileTests,
    runWorkspaceTests,
    fmtWorkspace,
    runBenchmarks,
    pkgCommand,
    bundleApp,
    newProjectFromTemplate,
    checkProject,
    watchFile,
    runDoctor,
    setupToolchain,
    checkForUpdates,
    buildEmbedded,
    runBindgen,
    collectBugReport,
    buildGlobalFlags,
    emitProvider,
} from './commands';
import { installCompiler } from './install';
import { explainActions, runDiagCollection } from './problems';
import { buildWithProfile, profile, showDocs } from './reports';
import { ProgramRunner } from './runner';
import { FileTarget } from './targets';
import { debugFile, debugFunction, selectFunction, watchSessions, IrisDebugAdapterFactory, IrisDebugConfigurationProvider } from './debugAdapter';
import { IrisCodeLensProvider } from './codelens';
import { IrisTaskProvider } from './tasks';
import { IrisTestController } from './testController';

let outputChannel: vscode.OutputChannel;
let serverOutputChannel: vscode.OutputChannel;

export async function activate(context: vscode.ExtensionContext): Promise<void> {
    outputChannel = vscode.window.createOutputChannel('IRIS');
    serverOutputChannel = vscode.window.createOutputChannel('IRIS Language Server');
    context.subscriptions.push(outputChannel, serverOutputChannel);

    // Initialize Status Bar
    initStatusBar(context);
    updateStatusBar('starting', getIrisExe);

    const lenses = new IrisCodeLensProvider();
    const runner = new ProgramRunner(getIrisExe, outputChannel);
    // Register Commands
    context.subscriptions.push(
        // Backwards compatibility with older CodeLens providers.
        vscode.commands.registerCommand('iris.runFunction', (uri?: FileTarget) => runner.run(uri)),
        vscode.commands.registerCommand('iris.runFile', (uri?: FileTarget) => runner.run(uri)),
        vscode.commands.registerCommand('iris.runWithArgs', (uri?: FileTarget) => runner.runWithArgs(uri)),
        vscode.commands.registerCommand('iris.stop', () => runner.stop()),
        runner,
        vscode.commands.registerCommand('iris.buildFile', (uri?: FileTarget) => runIrisFile(uri, 'build', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.checkFile', (uri?: FileTarget) => runIrisFile(uri, 'check', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.runInTerminal', (uri?: FileTarget) => runInTerminalWithInput(uri, getIrisExe)),
        vscode.commands.registerCommand('iris.debugFile', (uri?: FileTarget) => debugFile(uri)),
        vscode.commands.registerCommand('iris.debugFileNative', (uri?: FileTarget) => debugFile(uri, true)),
        vscode.commands.registerCommand('iris.debugEntry', (uri?: FileTarget) => debugFile(uri, false, true)),
        vscode.commands.registerCommand('iris.debugFunction', (uri?: FileTarget, name?: string) => debugFunction(uri, name)),
        vscode.commands.registerCommand('iris.pickProcessId', () => vscode.window.showInputBox({
            title: 'Attach IRIS debugger', prompt: 'Enter the process ID of the running IRIS binary',
            validateInput: value => /^[1-9]\d*$/.test(value) ? undefined : 'Enter a positive integer process ID.',
        })),
        vscode.commands.registerCommand('iris.openRepl', () => openRepl(context, getIrisExe)),
        vscode.commands.registerCommand('iris.restartLsp', () => restartLsp(getIrisExe, serverOutputChannel)),
        vscode.commands.registerCommand('iris.stopLsp', () => stopLsp(getIrisExe)),
        vscode.commands.registerCommand('iris.showIR', () => showEmit('ir', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showLLVM', () => showEmit('llvm', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showVersion', () => showFullVersion(getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showEmit', () => showEmitPick(getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showGraph', () => showEmit('graph', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showCuda', () => showEmit('cuda', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showSimd', () => showEmit('simd', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.explainError', (code?: string) => explainErrorCode(getIrisExe, outputChannel, code)),
        vscode.commands.registerCommand('iris.checkFormat', () => checkFormatting(getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.runTests', () => runFileTests(getIrisExe)),
        vscode.commands.registerCommand('iris.runWorkspaceTests', () => runWorkspaceTests(getIrisExe)),
        vscode.commands.registerCommand('iris.fmtWorkspace', () => fmtWorkspace(getIrisExe)),
        vscode.commands.registerCommand('iris.runBench', () => runBenchmarks(getIrisExe)),
        vscode.commands.registerCommand('iris.generateDocs', (uri?: FileTarget) => showDocs(uri, getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.pkg', () => pkgCommand(getIrisExe)),
        vscode.commands.registerCommand('iris.buildGui', (uri?: FileTarget) => runIrisFile(uri, 'build', getIrisExe, outputChannel, true)),
        vscode.commands.registerCommand('iris.bundleApp', () => bundleApp(getIrisExe)),
        vscode.commands.registerCommand('iris.newProject', () => newProjectFromTemplate(getIrisExe)),
        vscode.commands.registerCommand('iris.checkWorkspace', () => checkProject(getIrisExe)),
        vscode.commands.registerCommand('iris.watchFile', () => watchFile(getIrisExe)),
        vscode.commands.registerCommand('iris.doctor', () => runDoctor(getIrisExe)),
        vscode.commands.registerCommand('iris.profileFile', (uri?: FileTarget) => profile(uri, getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.buildWithProfile', (uri?: FileTarget) => buildWithProfile(uri, getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.showMeta', () => showEmit('meta', getIrisExe, outputChannel)),
        vscode.commands.registerCommand('iris.install', async () => {
            if (!await installCompiler()) { return; }
            await restartLsp(getIrisExe, serverOutputChannel, true);
            const next = await vscode.window.showInformationMessage(
                'IRIS is installed. New terminals know the command iris, too.', 'Create a Project',
            );
            if (next) { void vscode.commands.executeCommand('iris.newProject'); }
        }),
        vscode.commands.registerCommand('iris.setup', () => setupToolchain(getIrisExe)),
        vscode.commands.registerCommand('iris.checkForUpdates', () => checkForUpdates(getIrisExe)),
        vscode.commands.registerCommand('iris.buildEmbedded', () => buildEmbedded(getIrisExe)),
        vscode.commands.registerCommand('iris.bindgen', () => runBindgen(getIrisExe)),
        vscode.commands.registerCommand('iris.bugReport', () => collectBugReport(getIrisExe)),
        vscode.commands.registerCommand('iris.selectExecutable', async () => {
            const previous = vscode.workspace.getConfiguration('iris').get('executablePath');
            if (await selectIrisExecutable() && previous === vscode.workspace.getConfiguration('iris').get('executablePath')) {
                // A changed setting is already handled by onDidChangeConfiguration.
                await restartLsp(getIrisExe, serverOutputChannel);
            }
        }),
        vscode.commands.registerCommand('iris.diagnostics', () => {
            outputChannel.clear();
            outputChannel.appendLine('=== IRIS executable resolution ===');
            outputChannel.appendLine('');
            outputChannel.appendLine(`selected: ${getIrisExe()}`);
            outputChannel.appendLine('');
            outputChannel.appendLine('candidates (best first):');
            for (const line of diagnoseCandidates()) {
                outputChannel.appendLine(line);
            }
            outputChannel.show(true);
        }),
        vscode.commands.registerCommand('iris.serverMenu', () => showServerMenu(context, client !== undefined, {
            restartLsp: () => restartLsp(getIrisExe, serverOutputChannel),
            stopLsp: () => stopLsp(getIrisExe),
            startLsp: () => startLspClient(getIrisExe, serverOutputChannel),
            showServerOutput: () => serverOutputChannel.show(),
            openRepl: () => openRepl(context, getIrisExe),
            showFullVersion: () => showFullVersion(getIrisExe, outputChannel),
        })),
        vscode.commands.registerCommand('iris.runTest', async (target?: FileTarget, name?: string) => {
            const fn = await selectFunction(target, name, true);
            if (!fn) { return; }
            const exe = getIrisExe();
            const flags = buildGlobalFlags(vscode.workspace.getConfiguration('iris', fn.uri));
            const args = await namedTestArgs(exe, fn.uri.fsPath, fn.name);
            vscode.window.createTerminal({
                name: 'IRIS Test — ' + fn.name, shellPath: exe, shellArgs: [...flags, ...args],
                cwd: vscode.Uri.joinPath(fn.uri, '..'),
            }).show();
        }),
        vscode.commands.registerCommand('iris.debugTest', (target?: FileTarget, name?: string) => debugFunction(target, name, true)),
    );

    const selector = { scheme: 'file', language: 'iris' };
    context.subscriptions.push(
        lenses,
        vscode.languages.registerCodeLensProvider(selector, lenses),
        vscode.languages.registerCodeActionsProvider(selector, explainActions,
            { providedCodeActionKinds: [vscode.CodeActionKind.QuickFix] }),
        vscode.workspace.onDidChangeTextDocument(event => {
            if (event.contentChanges.length) { runDiagCollection.delete(event.document.uri); }
        }),
    );

    // Register Text Document Content Provider for emitting IR/LLVM
    context.subscriptions.push(
        emitProvider,
        vscode.workspace.registerTextDocumentContentProvider('iris-emit', emitProvider),
        // "Go to Definition" on a standard function.
        vscode.workspace.registerTextDocumentContentProvider('iris-stdlib', libraryProvider),
        vscode.workspace.onDidCloseTextDocument(doc => {
            // Changing the language also closes and reopens the document.
            if (doc.uri.scheme === 'iris-emit') {
                setImmediate(() => {
                    if (!vscode.workspace.textDocuments.some(d => d.uri.toString() === doc.uri.toString())) {
                        emitProvider.close(doc.uri);
                    }
                });
            }
        }),
    );

    // Register Debug Adapter Descriptor Factory
    context.subscriptions.push(
        vscode.debug.registerDebugAdapterDescriptorFactory('iris', new IrisDebugAdapterFactory(getIrisExe)),
        vscode.debug.registerDebugConfigurationProvider('iris', new IrisDebugConfigurationProvider(getIrisExe)),
        watchSessions(),
    );

    // Register Task Provider
    context.subscriptions.push(
        vscode.tasks.registerTaskProvider('iris', new IrisTaskProvider(getIrisExe)),
        new IrisTestController(getIrisExe, outputChannel),
    );

    // Format on save (opt-in)
    context.subscriptions.push(
        vscode.workspace.onWillSaveTextDocument(e => {
            const cfg = vscode.workspace.getConfiguration('iris');
            if (cfg.get<boolean>('formatOnSave', false) && e.document.languageId === 'iris') {
                const editor = vscode.window.visibleTextEditors.find(
                    ed => ed.document.uri.toString() === e.document.uri.toString(),
                );
                const tabSize =
                    typeof editor?.options.tabSize === 'number'
                        ? editor.options.tabSize
                        : cfg.get<number>('format.indentSize', 4);
                const insertSpaces =
                    typeof editor?.options.insertSpaces === 'boolean'
                        ? editor.options.insertSpaces
                        : true;
                e.waitUntil(
                    vscode.commands
                        .executeCommand<vscode.TextEdit[]>(
                            'vscode.executeFormatDocumentProvider',
                            e.document.uri,
                            { tabSize, insertSpaces },
                        )
                        .then(edits => edits ?? []),
                );
            }
        }),
    );

    // Settings that are only read at server startup need a restart to apply:
    // the executable choice, and the inlay-hint flags sent as
    // initializationOptions.
    context.subscriptions.push(
        vscode.workspace.onDidChangeConfiguration(async e => {
            if (e.affectsConfiguration('iris.codeLens')) { lenses.refresh(); }
            if (e.affectsConfiguration('iris.executablePath')) {
                resetIrisExeCache();
                await restartLsp(getIrisExe, serverOutputChannel, true);
            } else if (
                e.affectsConfiguration('iris.inlayHints.enabled') ||
                e.affectsConfiguration('iris.inlayHints.typeHints') ||
                e.affectsConfiguration('iris.format.indentSize') ||
                e.affectsConfiguration('iris.format.maxLineWidth') ||
                e.affectsConfiguration('iris.maxNumberOfProblems') ||
                e.affectsConfiguration('iris.strictEffects')
            ) {
                await restartLsp(getIrisExe, serverOutputChannel, true);
            }
        }),
    );

    // Debugging and file commands do not depend on an LSP handshake.
    void startLspClient(getIrisExe, serverOutputChannel).catch(error => {
        serverOutputChannel.appendLine('IRIS language server — ' + String(error));
        updateStatusBar('error', getIrisExe);
    });

    // Follow the compiler being built in the workspace: when `cargo build`
    // replaces target/{debug,release}/iris, restart the server on the new
    // build so diagnostics come from the compiler as it now is. Polled rather
    // than watched through VS Code, whose `files.watcherExclude` commonly
    // hides `target/`. An explicit working non-workspace `executablePath` is left alone.
    let pending: NodeJS.Timeout | undefined;
    context.subscriptions.push({ dispose: () => clearTimeout(pending) });
    const onBuild = (changedPath: string, curr: fs.Stats, prev: fs.Stats) => {
        if (curr.mtimeMs === prev.mtimeMs || curr.mtimeMs === 0) {
            return;
        }
        const rawConfigured = vscode.workspace.getConfiguration('iris').get<string>('executablePath', '').trim();
        const configuredTarget = resolveConfiguredPath(rawConfigured);
        if (configuredTarget && !isWorkspaceBuild(configuredTarget) && probeIrisExe(configuredTarget).ok) {
            return;
        }
        if (pending) {
            clearTimeout(pending);
        }
        // Let the linker finish writing and verify `--version` passes before
        // restarting, so mid-link states never trigger spurious crash popups.
        pending = setTimeout(() => {
            pending = undefined;
            if (!probeIrisExe(changedPath).ok) {
                return;
            }
            serverOutputChannel.appendLine('IRIS: the workspace compiler was rebuilt; restarting the language server');
            void restartLsp(getIrisExe, serverOutputChannel, true);
        }, 3000);
    };
    for (const build of allWorkspaceBuilds()) {
        const listener = (curr: fs.Stats, prev: fs.Stats) => onBuild(build, curr, prev);
        fs.watchFile(build, { interval: 2000 }, listener);
        context.subscriptions.push({ dispose: () => fs.unwatchFile(build, listener) });
    }
}

export function deactivate(): Thenable<void> | undefined {
    runDiagCollection.dispose();
    return shutdownLsp();
}
