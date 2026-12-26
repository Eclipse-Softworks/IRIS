import * as vscode from 'vscode';
import * as child_process from 'child_process';
import * as path from 'path';
import * as fs from 'fs';
import { promisify } from 'util';
import { getIrisVersionInfo, clearVersionCache } from './statusBar';
import { FileTarget, savedIrisFile } from './targets';
import { publishProblems, runDiagCollection } from './problems';

const execFile = promisify(child_process.execFile);
const testSupport = new Map<string, Promise<boolean>>();

/** Old compilers only support substring filters. Probe once per build. */
export async function namedTestArgs(exe: string, file: string, name: string): Promise<string[]> {
    const key = exe + ':' + (await fs.promises.stat(exe).catch(() => undefined))?.mtimeMs;
    let exact = testSupport.get(key);
    if (!exact) {
        exact = execFile(exe, ['test', '--help'], { timeout: 5000, windowsHide: true })
            .then(r => r.stdout.includes('--exact '), () => false);
        testSupport.set(key, exact);
    }
    return ['test', file, await exact ? '--exact' : '--filter', name];
}

class IrisEmitProvider implements vscode.TextDocumentContentProvider, vscode.Disposable {
    private readonly documents = new Map<string, string>();
    private readonly changed = new vscode.EventEmitter<vscode.Uri>();
    readonly onDidChange = this.changed.event;

    provideTextDocumentContent(uri: vscode.Uri): string { return this.documents.get(uri.toString()) ?? ''; }
    update(uri: vscode.Uri, content: string): void {
        this.documents.set(uri.toString(), content);
        this.changed.fire(uri);
    }
    close(uri: vscode.Uri): void { this.documents.delete(uri.toString()); }
    dispose(): void { this.changed.dispose(); this.documents.clear(); }
}
export const emitProvider = new IrisEmitProvider();

/** Builds or checks a file. Running one is the work of `ProgramRunner`. */
export async function runIrisFile(
    target: FileTarget,
    subcommand: 'build' | 'check',
    getIrisExe: () => string,
    output: vscode.OutputChannel,
    forceGui?: boolean,
): Promise<void> {
    const uri = await savedIrisFile(target);
    if (!uri) { return; }
    const file = uri.fsPath;
    const exe = getIrisExe();
    const cfg = vscode.workspace.getConfiguration('iris', uri);
    const args = subcommand === 'check'
        ? [...buildGlobalFlags(cfg), '--error-format', 'json', 'check', file]
        : buildRunArgs(file, subcommand, cfg, forceGui);
    const title = 'iris ' + subcommand + ' ' + path.basename(file);
    const start = Date.now();
    runDiagCollection.clear();
    output.clear();
    output.show(true);
    output.appendLine('$ ' + title + '\n');
    await vscode.window.withProgress({
        location: vscode.ProgressLocation.Notification, title, cancellable: true,
    }, (_progress, token) => new Promise<void>(resolve => {
        const proc = child_process.spawn(exe, args, {
            shell: false, windowsHide: true, cwd: path.dirname(file), stdio: ['ignore', 'pipe', 'pipe'],
        });
        const cancel = token.onCancellationRequested(() => proc.kill());
        // Buffer until close so split UTF-8, partial lines and multiple
        // diagnostics in separate chunks reach the Problems pane together.
        let stderr = '';
        let failedToStart = false;
        proc.stdout.setEncoding('utf8').on('data', (data: string) => output.append(data));
        proc.stderr.setEncoding('utf8').on('data', (data: string) => {
            stderr += data;
            if (subcommand !== 'check') { output.append(data); }
        });
        proc.on('error', err => {
            failedToStart = true;
            output.appendLine(err.message);
            void vscode.window.showErrorMessage('IRIS could not launch ' + exe, 'Select Compiler')
                .then(action => { if (action) { void vscode.commands.executeCommand('iris.selectExecutable'); } });
        });
        proc.on('close', code => {
            cancel.dispose();
            if (token.isCancellationRequested) {
                output.appendLine('\nCancelled');
            } else if (!failedToStart) {
                if (subcommand === 'check') {
                    for (const line of stderr.trimEnd().split(/\r?\n/)) {
                        try { output.appendLine(JSON.parse(line).rendered ?? line); }
                        catch { if (line) { output.appendLine(line); } }
                    }
                }
                publishProblems(stderr, file);
                const time = cfg.get('showTimingOnRun', true) ? ' in ' + (Date.now() - start) + 'ms' : '';
                output.appendLine('\n' + (code === 0 ? '✓ Done' : '✗ Failed') + ' (exit ' + code + ')' + time);
                if (code !== 0) {
                    void vscode.window.showErrorMessage(title + ' failed', 'Show Problems', 'Show Output').then(action => {
                        if (action === 'Show Problems') { void vscode.commands.executeCommand('workbench.actions.view.problems'); }
                        if (action === 'Show Output') { output.show(); }
                    });
                }
            }
            resolve();
        });
    }));
}

export async function runInTerminalWithInput(target: FileTarget, getIrisExe: () => string): Promise<void> {
    const uri = await savedIrisFile(target);
    if (!uri) { return; }
    const cfg = vscode.workspace.getConfiguration('iris', uri);
    const args = buildRunArgs(uri.fsPath, 'run', cfg, undefined, configuredArgs(cfg));
    vscode.window.createTerminal({
        name: 'IRIS — ' + path.basename(uri.fsPath), shellPath: getIrisExe(), shellArgs: args, cwd: path.dirname(uri.fsPath),
    }).show();
}

/**
 * Top-level compiler flags configured by workspace/user settings (`iris.*`).
 *
 * Passed before any subcommand so every command (`run`, `build`, `check`,
 * `test`, `watch`, `--emit`) honors strict ownership/effect/SIMD/GPU/defines.
 */
export function buildGlobalFlags(
    cfg: { get<T>(key: string, defaultValue: T): T },
): string[] {
    const args: string[] = [];
    if (cfg.get<boolean>('sandbox', false)) {
        args.push('--sandbox');
    }
    if (cfg.get<boolean>('noCache', false)) {
        args.push('--no-cache');
    }
    if (cfg.get<boolean>('strictEffects', false)) {
        args.push('--strict-effects');
    }
    if (cfg.get<boolean>('strictOwnership', false)) {
        args.push('--strict-ownership');
    }
    if (cfg.get<boolean>('simd', false)) {
        args.push('--simd');
    }
    const gpu = cfg.get<string>('gpu', '').trim();
    if (gpu) {
        args.push('--gpu', gpu);
    }
    const defines = cfg.get<string[]>('defines', []);
    if (Array.isArray(defines)) {
        for (const entry of defines) {
            const sym = typeof entry === 'string' ? entry.trim() : '';
            if (sym) {
                args.push('-D', sym);
            }
        }
    }
    return args;
}

/** Splits a line into arguments. Quotes keep spaces; a backslash is a plain character, as in Windows paths. */
export function splitArgs(line: string): string[] {
    const args: string[] = [];
    let arg: string | undefined;
    let quote = '';
    for (const c of line) {
        if (quote) {
            if (c === quote) { quote = ''; } else { arg += c; }
        } else if (c === '"' || c === "'") {
            quote = c;
            arg ??= '';
        } else if (/\s/.test(c)) {
            if (arg !== undefined) { args.push(arg); arg = undefined; }
        } else {
            arg = (arg ?? '') + c;
        }
    }
    if (arg !== undefined) { args.push(arg); }
    return args;
}

/** The `iris.run.args` setting, without anything that is not text. */
export function configuredArgs(cfg: { get<T>(key: string, defaultValue: T): T }): string[] {
    const args = cfg.get<unknown>('run.args', []);
    return Array.isArray(args) ? args.filter((arg): arg is string => typeof arg === 'string') : [];
}

/**
 * Command line for `iris run` / `iris build`.
 *
 * Put compiler-wide flags before the subcommand. The output path and
 * GUI option belong to build, and native debug info requires a host target.
 */
export function buildRunArgs(
    filePath: string,
    subcommand: 'run' | 'build',
    cfg: { get<T>(key: string, defaultValue: T): T },
    forceGui?: boolean,
    programArgs: string[] = [],
): string[] {
    const args = buildGlobalFlags(cfg);
    if (subcommand === 'build') {
        // --target only affects llvm/binary outputs, so it is a build-only flag.
        const target = cfg.get<string>('target', '').trim();
        if (target) {
            args.push('--target', target);
        }
        // Debug info applies to host builds only; the compiler rejects -g with --target.
        if (cfg.get<boolean>('build.debugInfo', false) && !target) {
            args.push('-g');
        }
        args.push(subcommand);
        if (forceGui ?? cfg.get<boolean>('build.gui', false)) {
            args.push('--gui');
        }
        const outBinary = filePath.replace(/\.iris$/, '') + (process.platform === 'win32' ? '.exe' : '');
        args.push('-o', outBinary, filePath);
        return args;
    }
    args.push(subcommand, filePath);
    if (programArgs.length) { args.push('--', ...programArgs); }
    return args;
}

export function openRepl(
    _context: vscode.ExtensionContext,
    getIrisExe: () => string
): void {
    const exe = getIrisExe();
    const existing = vscode.window.terminals.find(t => t.name === 'IRIS REPL');
    if (existing) {
        existing.show();
        return;
    }
    const terminal = vscode.window.createTerminal({
        name: 'IRIS REPL',
        shellPath: exe,
        shellArgs: ['repl'],
    });
    terminal.show();
}

/** Emit kinds worth showing in the editor, i.e. the ones producing text. */
export const TEXT_EMIT_KINDS = [
    'ir',
    'llvm',
    'llvm-complete',
    'cuda',
    'cuda-ptx',
    'simd',
    'graph',
    'onnx',
    'tensorrt',
    'pgo-instrument',
    'pgo-optimize',
] as const;

export type EmitKind = (typeof TEXT_EMIT_KINDS)[number];

/** Syntax to display each emit kind with. */
function emitLanguageId(kind: EmitKind | 'meta'): string {
    switch (kind) {
        case 'llvm':
        case 'llvm-complete':
        case 'cuda':
        case 'simd':
        case 'pgo-instrument':
        case 'pgo-optimize':
            return 'llvm';
        case 'meta':
        case 'onnx':
        case 'graph':
            return 'json';
        default:
            return 'plaintext';
    }
}

export async function showEmit(
    kind: EmitKind | 'meta',
    getIrisExe: () => string,
    outputChannel: vscode.OutputChannel
): Promise<void> {
    const file = await savedIrisFile();
    if (!file) { return; }
    const filePath = file.fsPath;
    const emitArgs = [...buildGlobalFlags(vscode.workspace.getConfiguration('iris', file)),
        ...(kind === 'meta' ? ['meta'] : ['--emit', kind]), filePath];
    try {
        const result = await vscode.window.withProgress({
            location: vscode.ProgressLocation.Notification, title: 'IRIS — Emit ' + kind, cancellable: true,
        }, async (_progress, token) => {
            const controller = new AbortController();
            const cancel = token.onCancellationRequested(() => controller.abort());
            try {
                return await execFile(getIrisExe(), emitArgs, {
                    timeout: 60000, windowsHide: true, maxBuffer: 64 * 1024 * 1024,
                    cwd: path.dirname(filePath), signal: controller.signal,
                });
            } finally { cancel.dispose(); }
        });
        const uri = file.with({ scheme: 'iris-emit', path: file.path + '.' + kind });
        emitProvider.update(uri, result.stdout);
        const doc = await vscode.workspace.openTextDocument(uri);
        const preview = await vscode.languages.setTextDocumentLanguage(doc, emitLanguageId(kind));
        await vscode.window.showTextDocument(preview, vscode.ViewColumn.Beside, true);
    } catch (err: any) {
        if (err?.name === 'AbortError') { return; }
        const stderr = err?.stderr?.toString() ?? '';
        outputChannel.appendLine('iris --emit ' + kind + ' failed — ' + (stderr || err.message));
        publishProblems(stderr, filePath);
        outputChannel.show();
    }
}

/** Ask which emit kind to show, then show it. */
export async function showEmitPick(
    getIrisExe: () => string,
    outputChannel: vscode.OutputChannel
): Promise<void> {
    const picked = await vscode.window.showQuickPick([...TEXT_EMIT_KINDS], {
        title: 'IRIS: Show Compiler Output',
        placeHolder: 'Select an --emit kind',
    });
    if (picked) {
        await showEmit(picked as EmitKind, getIrisExe, outputChannel);
    }
}

export function showFullVersion(
    getIrisExe: () => string,
    outputChannel: vscode.OutputChannel
): void {
    clearVersionCache();
    const info = getIrisVersionInfo(getIrisExe);
    if (info.fullOutput) {
        outputChannel.clear();
        outputChannel.appendLine('=== IRIS Compiler Version Info ===');
        outputChannel.appendLine('');
        outputChannel.appendLine(info.fullOutput);
        outputChannel.show(true);
    } else {
        vscode.window.showWarningMessage(
            'Could not retrieve IRIS version info. Is the iris executable in your PATH?'
        );
    }
}

/** Run an iris subcommand in a dedicated terminal, reusing one per name. */
function runInTerminal(name: string, exe: string, args: string[], cwd?: string): void {
    const existing = vscode.window.terminals.find(t => t.name === name);
    if (existing) {
        existing.dispose();
    }
    const terminal = vscode.window.createTerminal({ name, shellPath: exe, shellArgs: args, cwd });
    terminal.show();
}

/** The active .iris file, saved, or undefined with a warning already shown. */
async function activeIrisFile(): Promise<string | undefined> {
    return (await savedIrisFile())?.fsPath;
}

/**
 * Explain an error code via `iris explain`.
 *
 * Defaults to a code taken from a diagnostic at the cursor, since that is
 * almost always the one being asked about.
 */
export async function explainErrorCode(
    getIrisExe: () => string,
    outputChannel: vscode.OutputChannel,
    requestedCode?: string,
): Promise<void> {
    const editor = vscode.window.activeTextEditor;
    let seed = '';
    if (editor) {
        const pos = editor.selection.active;
        const hit = vscode.languages
            .getDiagnostics(editor.document.uri)
            .find(d => d.range.contains(pos) && typeof d.code === 'string');
        if (hit) {
            seed = String(hit.code);
        }
    }

    const code = typeof requestedCode === 'string' ? requestedCode : await vscode.window.showInputBox({
        title: 'IRIS: Explain Error Code',
        prompt: 'Error code to explain (e.g. E0100)',
        value: seed,
        validateInput: v => (/^E\d{4}$/i.test(v.trim()) ? null : 'Expected a code like E0100'),
    });
    if (!code) {
        return;
    }

    const exe = getIrisExe();
    try {
        const { stdout: out } = await execFile(exe, ['explain', code.trim().toUpperCase()], {
            encoding: 'utf8',
            timeout: 10000,
            windowsHide: true,
        });
        outputChannel.clear();
        outputChannel.appendLine(out);
        outputChannel.show(true);
    } catch (err: any) {
        outputChannel.appendLine(`iris explain ${code} failed: ${err.message || err}`);
        outputChannel.show();
    }
}

/** Verify formatting without modifying, via `iris fmt --check`. */
export async function checkFormatting(
    getIrisExe: () => string,
    outputChannel: vscode.OutputChannel
): Promise<void> {
    const filePath = await activeIrisFile();
    if (!filePath) {
        return;
    }
    const exe = getIrisExe();
    try {
        const { stdout: out } = await execFile(exe, ['fmt', '--check', filePath], {
            encoding: 'utf8',
            timeout: 30000,
            windowsHide: true,
        });
        outputChannel.appendLine(out.trim() || `✓ ${path.basename(filePath)} is correctly formatted.`);
        vscode.window.showInformationMessage(`IRIS: ${path.basename(filePath)} is correctly formatted.`);
    } catch (err: any) {
        // A non-zero exit is the documented signal for "needs formatting".
        const detail = (err?.stdout?.toString?.() ?? '') + (err?.stderr?.toString?.() ?? '');
        outputChannel.appendLine(detail.trim() || `${path.basename(filePath)} needs formatting.`);
        outputChannel.show(true);
        const choice = await vscode.window.showWarningMessage(
            `IRIS: ${path.basename(filePath)} is not correctly formatted.`,
            'Format Now',
        );
        if (choice === 'Format Now') {
            await vscode.commands.executeCommand('editor.action.formatDocument');
        }
    }
}

/** Run every `test_` function in the active file. */
export async function runFileTests(getIrisExe: () => string): Promise<void> {
    const filePath = await activeIrisFile();
    if (!filePath) {
        return;
    }
    const flags = buildGlobalFlags(vscode.workspace.getConfiguration('iris'));
    runInTerminal('IRIS Tests', getIrisExe(), [...flags, 'test', filePath], path.dirname(filePath));
}

/** Run all tests in the workspace (`iris test`). */
export function runWorkspaceTests(getIrisExe: () => string): void {
    const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    const flags = buildGlobalFlags(vscode.workspace.getConfiguration('iris'));
    runInTerminal('IRIS Test Suite', getIrisExe(), [...flags, 'test'], cwd);
}

/** Format all .iris files in the workspace (`iris fmt`). */
export function fmtWorkspace(getIrisExe: () => string): void {
    const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    runInTerminal('IRIS Formatter', getIrisExe(), ['fmt'], cwd);
}


/** Run benchmarks in the active file. */
export async function runBenchmarks(getIrisExe: () => string): Promise<void> {
    const filePath = await activeIrisFile();
    if (!filePath) {
        return;
    }
    runInTerminal('IRIS Bench', getIrisExe(), ['bench', filePath], path.dirname(filePath));
}

/** What `iris pkg` can do, as its own help says it. */
export const PKG_COMMANDS: Record<string, string> = {
    init: 'Create iris.toml',
    add: 'Add a dependency from a folder, Git or the registry',
    remove: 'Remove a dependency',
    install: 'Fetch all dependencies into .iris/deps',
    update: 'Update dependencies to the latest matching version',
    list: 'List dependencies and their locked versions',
    tree: 'Show direct and indirect dependencies',
    check: 'Check that all dependencies are installed',
    verify: 'Compare the installed files with the checksums in iris.lock',
    build: 'Install dependencies and build the project',
    run: 'Install dependencies, build and run',
    vendor: 'Copy all dependencies for use without a network',
    clean: 'Remove the installed dependencies',
    search: 'Find packages in the registry',
    publish: 'Publish this package to a registry',
    serve: 'Serve a registry folder over HTTP',
};

/** Drive the package manager: `iris pkg <cmd>`. */
export async function pkgCommand(getIrisExe: () => string): Promise<void> {
    const picked = await vscode.window.showQuickPick(
        Object.entries(PKG_COMMANDS).map(([label, description]) => ({ label, description })),
        { title: 'IRIS: Package Manager', placeHolder: 'Choose what to do', matchOnDescription: true },
    );
    if (!picked) {
        return;
    }
    const sub = picked.label;

    const args = ['pkg', sub];
    if (sub === 'serve') {
        const folder = await vscode.window.showOpenDialog({
            canSelectFiles: false, canSelectFolders: true, title: 'Registry folder to serve over HTTP',
        });
        if (!folder?.length) { return; }
        args.push(folder[0].fsPath);
    } else if (sub === 'add' || sub === 'remove' || sub === 'search' || sub === 'update') {
        const promptMap: Record<string, string> = {
            add: 'Package name, --path <dir>, --git <url>, or --registry <name>',
            remove: 'Package name to remove',
            search: 'Search text for registry packages',
            update: 'Optional dependency name (leave empty to update all)',
        };
        const value = await vscode.window.showInputBox({
            title: `IRIS: pkg ${sub}`,
            prompt: promptMap[sub],
        });
        if (value === undefined) {
            return;
        }
        if (value.trim()) {
            args.push(...splitArgs(value));
        } else if (sub !== 'update') {
            return;
        }
    }

    const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    runInTerminal('IRIS Package Manager', getIrisExe(), args, cwd);
}

/** Package and optionally install a standalone desktop application (`iris bundle`). */
export async function bundleApp(getIrisExe: () => string): Promise<void> {
    const choice = await vscode.window.showQuickPick(
        [
            { label: 'Portable Directory (auto)', format: 'auto', install: false },
            { label: 'Portable Zip Archive (--format zip)', format: 'zip', install: false },
            { label: 'Windows Inno Setup Script (--format inno)', format: 'inno', install: false },
            { label: 'macOS App Bundle (--format app)', format: 'app', install: false },
            { label: 'Linux AppImage / AppDir (--format appimage)', format: 'appimage', install: false },
            { label: 'Bundle & Install onto Host OS (--install)', format: 'auto', install: true },
        ],
        { title: 'IRIS: Bundle Standalone Application', placeHolder: 'Choose distribution action' },
    );
    if (!choice) {
        return;
    }

    const activeFile = vscode.window.activeTextEditor?.document.fileName;
    const workspaceRoot = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    const targetDir = activeFile && activeFile.endsWith('.iris')
        ? path.dirname(activeFile)
        : workspaceRoot;
    if (!targetDir) {
        vscode.window.showWarningMessage('Open a workspace folder or .iris project file first.');
        return;
    }

    const manifestPath = path.join(targetDir, 'iris.toml');
    const bundleInput = fs.existsSync(manifestPath)
        ? targetDir
        : (activeFile && activeFile.endsWith('.iris') ? activeFile : targetDir);

    const args = ['bundle'];
    if (vscode.workspace.getConfiguration('iris').get<boolean>('bundle.release', true)) {
        args.push('--release');
    }
    if (choice.install) {
        args.push('--install');
    } else if (choice.format !== 'auto') {
        args.push('--format', choice.format);
    }
    args.push(bundleInput);

    runInTerminal('IRIS Bundle', getIrisExe(), args, targetDir);
}

/** Scaffold a new IRIS project (`iris new [TEMPLATE] NAME`). */
export async function newProjectFromTemplate(getIrisExe: () => string): Promise<void> {
    const template = await vscode.window.showQuickPick(
        [
            { label: 'ui', description: 'Native desktop UI application with std.ui and [app] manifest' },
            { label: 'app', description: 'General native application project' },
            { label: 'cli', description: 'Command-line tool parsing args()' },
            { label: 'server', description: 'HTTP / TCP network service' },
            { label: 'ros2', description: 'ROS 2 robotics node (std.ros2)' },
            { label: 'controller', description: 'Allocation-free controller loop' },
        ],
        { title: 'IRIS: New Project Template', placeHolder: 'Select project template' },
    );
    if (!template) {
        return;
    }
    const name = await vscode.window.showInputBox({
        title: `IRIS: New ${template.label} Project`,
        prompt: 'Enter project directory name',
        value: `my_${template.label}_project`,
        validateInput: v => (/^[a-zA-Z0-9_-]+$/.test(v.trim()) ? null : 'Use letters, digits, _ or -'),
    });
    if (!name) {
        return;
    }
    const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    runInTerminal('IRIS New Project', getIrisExe(), ['new', template.label, name.trim()], cwd);
}

/** Run `iris check` across the workspace or active directory without linking. */
export function checkProject(getIrisExe: () => string): void {
    const cfg = vscode.workspace.getConfiguration('iris');
    const args = [...buildGlobalFlags(cfg), 'check'];
    const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath
        ?? (vscode.window.activeTextEditor ? path.dirname(vscode.window.activeTextEditor.document.fileName) : undefined);
    runInTerminal('IRIS Check', getIrisExe(), args, cwd);
}

/** Watch the active .iris file (`iris watch [--test|--check] <file>`). */
export async function watchFile(getIrisExe: () => string): Promise<void> {
    const filePath = await activeIrisFile();
    if (!filePath) {
        return;
    }
    const mode = await vscode.window.showQuickPick(
        [
            { label: 'run', description: 'Re-run program on every save' },
            { label: 'test', description: 'Re-run test_* suite on every save (--test)' },
            { label: 'check', description: 'Re-check types, borrows, and effects on every save (--check)' },
        ],
        { title: 'IRIS: Watch File', placeHolder: 'Select watch mode' },
    );
    if (!mode) {
        return;
    }
    const args = [...buildGlobalFlags(vscode.workspace.getConfiguration('iris')), 'watch'];
    if (mode.label === 'test') { args.push('--test'); }
    if (mode.label === 'check') { args.push('--check'); }
    args.push(filePath);
    runInTerminal('IRIS Watch', getIrisExe(), args, path.dirname(filePath));
}

/** Run `iris doctor` end-to-end toolchain diagnostics. */
export function runDoctor(getIrisExe: () => string): void {
    const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
    runInTerminal('IRIS Doctor', getIrisExe(), ['doctor'], cwd);
}

/** Download optional parts of the toolchain (`iris setup`). It asks before it installs. */
export async function setupToolchain(getIrisExe: () => string): Promise<void> {
    const picked = await vscode.window.showQuickPick([
        { label: 'toolchain', description: 'LLVM and the linker, to build programs without a system compiler' },
        { label: 'ui', description: 'Native windows, TLS and evolution libraries' },
        { label: 'ml', description: 'ONNX Runtime, to run trained models' },
        { label: 'wasm', description: 'WebAssembly support' },
        { label: 'base', description: 'The compiler and its runtime' },
    ], { title: 'IRIS: Set Up Toolchain', placeHolder: 'Choose the parts to install', canPickMany: true });
    if (picked?.length) {
        runInTerminal('IRIS Setup', getIrisExe(), ['setup', ...picked.map(item => item.label)]);
    }
}

/** Ask whether a newer compiler exists (`iris upgrade --check`). Nothing is installed. */
export function checkForUpdates(getIrisExe: () => string): void {
    runInTerminal('IRIS Updates', getIrisExe(), ['upgrade', '--check']);
}

/** Build an allocation-free microcontroller bundle (`iris embedded --target <target> <file>`). */
export async function buildEmbedded(getIrisExe: () => string): Promise<void> {
    const filePath = await activeIrisFile();
    if (!filePath) {
        return;
    }
    const target = await vscode.window.showQuickPick(
        ['cortex-m4f', 'cortex-m33', 'esp32-c3', 'esp32', 'arduino-uno'],
        { title: 'IRIS: Embedded Target', placeHolder: 'Select microcontroller profile' },
    );
    if (!target) {
        return;
    }
    runInTerminal('IRIS Embedded', getIrisExe(), ['embedded', '--target', target, filePath], path.dirname(filePath));
}

/** Generate IRIS FFI bindings from a C/C++ header (`iris bindgen`). */
export async function runBindgen(getIrisExe: () => string): Promise<void> {
    const uris = await vscode.window.showOpenDialog({
        canSelectMany: false,
        title: 'Select C/C++ Header (.h/.hpp)',
        filters: { 'C/C++ Headers': ['h', 'hpp', 'hh'] },
    });
    if (!uris || uris.length === 0) {
        return;
    }
    const headerPath = uris[0].fsPath;
    const libName = await vscode.window.showInputBox({
        title: 'IRIS Bindgen',
        prompt: 'Library name for @link(lib = "...") (optional)',
    });
    const outPath = headerPath.replace(/\.(h|hpp|hh)$/i, '_ffi.iris');
    const args = ['bindgen'];
    if (/\.hpp$|\.hh$/i.test(headerPath)) {
        args.push('--cpp');
    }
    if (libName && libName.trim()) {
        args.push('-l', libName.trim());
    }
    args.push('-o', outPath, headerPath);
    runInTerminal('IRIS Bindgen', getIrisExe(), args, path.dirname(headerPath));
}

/** Collect local compiler bug-report folder (`iris bug-report <file>`). */
export async function collectBugReport(getIrisExe: () => string): Promise<void> {
    const filePath = await activeIrisFile();
    if (!filePath) {
        return;
    }
    runInTerminal('IRIS Bug Report', getIrisExe(), ['bug-report', '--run', filePath], path.dirname(filePath));
}
