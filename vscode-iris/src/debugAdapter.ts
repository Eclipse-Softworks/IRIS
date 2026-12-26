import * as vscode from 'vscode';
import * as fs from 'fs/promises';
import * as path from 'path';
import { buildGlobalFlags, configuredArgs } from './commands';
import { discoverFunctions } from './discovery';
import { publishProblems, runDiagCollection } from './problems';
import { probeIrisExe } from './irisExe';
import { FileTarget, savedIrisFile, targetUri } from './targets';

const BRING = /^[ \t]*(?:pub[ \t]+)?bring[ \t]+(?:"([^"\n]+)"|([\w.]+))/gm;
const samePath = (file: string) => {
    const full = path.normalize(file);
    return process.platform === 'win32' ? full.toLowerCase() : full;
};

/** The files a program is made of, or undefined when it brings something other than files and std. */
async function programFiles(main: string): Promise<Set<string> | undefined> {
    const files = new Set<string>();
    const todo = [main];
    for (let file = todo.pop(); file !== undefined; file = todo.pop()) {
        if (files.has(samePath(file))) { continue; }
        files.add(samePath(file));
        const text = await fs.readFile(file, 'utf8').catch(() => undefined);
        if (text === undefined) { return undefined; }
        for (const [, local, name] of text.matchAll(BRING)) {
            if (local) { todo.push(path.resolve(path.dirname(file), local)); }
            else if (!name.startsWith('std.')) { return undefined; }
        }
    }
    return files;
}

/** Whether an enabled breakpoint is in one of the program's files. */
export async function hasBreakpoints(program: string): Promise<boolean> {
    const places = (vscode.debug.breakpoints ?? [])
        .filter((b): b is vscode.SourceBreakpoint => b.enabled && 'location' in b)
        .map(b => b.location.uri.fsPath)
        .filter(file => file.endsWith('.iris'));
    if (!places.length) { return false; }
    const files = await programFiles(program);
    return !files || places.some(file => files.has(samePath(file)));
}

/**
 * The trace debugger records the whole run before it shows anything. Without a
 * place to stop there is nothing to show, so the program can simply run.
 */
async function runsAtFullSpeed(config: vscode.DebugConfiguration, settings: vscode.WorkspaceConfiguration): Promise<boolean> {
    return config.noDebug === undefined && !config.native && !config.stopOnEntry && config.entryFunction === undefined
        && settings.get('debug.runWithoutBreakpoints', true) && !await hasBreakpoints(config.program);
}

export class IrisDebugAdapterFactory implements vscode.DebugAdapterDescriptorFactory {
    constructor(private readonly getIrisExe: () => string) {}

    createDebugAdapterDescriptor(session: vscode.DebugSession): vscode.DebugAdapterExecutable {
        const config = session.configuration;
        const uri = config.program ? vscode.Uri.file(config.program) : session.workspaceFolder?.uri;
        const settings = vscode.workspace.getConfiguration('iris', uri);
        const adapter = settings.get<string>('debug.nativeAdapter', '').trim();
        const options: vscode.DebugAdapterExecutableOptions = { cwd: config.cwd };
        if (config.native && adapter) {
            options.env = { IRIS_NATIVE_DAP: adapter };
        }
        return new vscode.DebugAdapterExecutable(this.getIrisExe(), [...buildGlobalFlags(settings), 'dap'], options);
    }
}

function invalid(message: string): null {
    void vscode.window.showErrorMessage(`IRIS debug — ${message}`);
    return null;
}

export function validateAttach(config: vscode.DebugConfiguration): string | undefined {
    const identifiers = [config.processId, config.pid, config.target].filter(v => v !== undefined);
    if (config.native === false) { return 'Attaching requires native debugging.'; }
    if (identifiers.length !== 1) { return 'Specify exactly one of processId, pid or target.'; }
    if (config.target !== undefined) {
        if (typeof config.target !== 'string' || !config.target.trim()) { return 'Enter a remote target such as localhost:3333.'; }
    } else {
        const pid = config.processId ?? config.pid;
        if (!/^[1-9]\d*$/.test(String(pid)) || !Number.isSafeInteger(Number(pid))) {
            return 'Enter a positive integer process ID.';
        }
    }
}

export class IrisDebugConfigurationProvider implements vscode.DebugConfigurationProvider {
    constructor(private readonly getIrisExe: () => string) {}

    provideDebugConfigurations(): vscode.DebugConfiguration[] {
        return [
            { type: 'iris', request: 'launch', name: 'Debug IRIS File', program: '${file}' },
            { type: 'iris', request: 'launch', name: 'Debug IRIS File (native)', program: '${file}', native: true },
            { type: 'iris', request: 'attach', name: 'Attach to IRIS Native Process', native: true, processId: '${command:iris.pickProcessId}' },
        ];
    }

    resolveDebugConfiguration(folder: vscode.WorkspaceFolder | undefined, config: vscode.DebugConfiguration): vscode.DebugConfiguration | null {
        if (!config.type && !config.request && !config.name) {
            const doc = vscode.window.activeTextEditor?.document;
            if (doc?.languageId !== 'iris') { return config; }
            if (doc.uri.scheme !== 'file') { return invalid('Save the active .iris file before pressing F5.'); }
            const settings = vscode.workspace.getConfiguration('iris', doc.uri);
            Object.assign(config, {
                type: 'iris', request: 'launch', name: 'Debug IRIS File',
                program: doc.uri.fsPath, native: settings.get('debug.native', false),
            });
        }
        if (config.request === 'attach') { config.native ??= true; }
        else if (!config.program) { return invalid('Choose a .iris file in the program field.'); }
        return config;
    }

    // launch.json variables (including command inputs) are resolved only at
    // this stage. Never try to stat a literal ${workspaceFolder} or ${file}.
    async resolveDebugConfigurationWithSubstitutedVariables(
        folder: vscode.WorkspaceFolder | undefined, config: vscode.DebugConfiguration,
    ): Promise<vscode.DebugConfiguration | null> {
        const attach = config.request === 'attach';
        if (attach) {
            const problem = validateAttach(config);
            if (problem) { return invalid(problem); }
        } else if (config.entryFunction !== undefined) {
            if (config.native) { return invalid('entryFunction requires trace mode. Set native to false.'); }
            if (typeof config.entryFunction !== 'string' || !/^[A-Za-z_]\w*$/.test(config.entryFunction)) {
                return invalid('entryFunction must be a function name without parentheses.');
            }
        }
        if (config.args !== undefined && (!Array.isArray(config.args) || config.args.some((arg: unknown) => typeof arg !== 'string'))) {
            return invalid('args must be an array of strings.');
        }
        const root = folder?.uri.fsPath;
        const resolve = (value: string) => path.isAbsolute(value) ? path.normalize(value) : root && path.resolve(root, value);
        if (!attach || config.program !== undefined) {
            const program = typeof config.program === 'string' && config.program.trim() && resolve(config.program);
            if (!program || (!attach && !program.endsWith('.iris'))) {
                return invalid(attach ? 'Choose an executable for symbol lookup.' : 'Choose an absolute or workspace-relative .iris file.');
            }
            const uri = vscode.Uri.file(program);
            if (!attach && !await savedIrisFile(uri)) { return null; }
            if (!(await fs.stat(program).catch(() => undefined))?.isFile()) {
                return invalid(`Program file does not exist or cannot be read — ${program}`);
            }
            config.program = program;
            if (!attach) {
                const settings = vscode.workspace.getConfiguration('iris', uri);
                config.stopOnEntry ??= settings.get('debug.stopOnEntry', false);
                if (await runsAtFullSpeed(config, settings)) {
                    config.noDebug = true;
                    config.irisFullSpeed = true;
                }
                if (config.args === undefined && (config.native || config.noDebug)) {
                    config.args = configuredArgs(settings);
                }
                if (!config.native && !config.noDebug && config.args?.length) {
                    return invalid('Program arguments need native mode, or a run without breakpoints.');
                }
            }
        }
        if (config.cwd !== undefined) {
            const cwd = typeof config.cwd === 'string' && config.cwd.trim() && resolve(config.cwd);
            if (!cwd || !(await fs.stat(cwd).catch(() => undefined))?.isDirectory()) {
                return invalid(`Invalid working directory — ${config.cwd}`);
            }
            config.cwd = cwd;
        } else {
            config.cwd = config.program ? path.dirname(config.program) : root;
        }
        const probe = probeIrisExe(this.getIrisExe());
        if (!probe.ok) {
            void vscode.window.showErrorMessage(`IRIS debugger could not start — ${probe.detail}`, 'Select Compiler', 'Diagnose')
                .then(action => {
                    if (action) { void vscode.commands.executeCommand(action === 'Diagnose' ? 'iris.diagnostics' : 'iris.selectExecutable'); }
                });
            return null;
        }
        return config;
    }
}

/** Says once why F5 did not record the run, and shows errors of a run in the Problems view. */
export function watchSessions(): vscode.Disposable {
    let told = false;
    return vscode.Disposable.from(
        vscode.debug.onDidStartDebugSession(session => {
            if (told || session.type !== 'iris' || !session.configuration.irisFullSpeed) { return; }
            told = true;
            vscode.debug.activeDebugConsole.appendLine('This program has no breakpoints, so it runs at full speed without the debugger. '
                + 'Set one to look inside, or turn off iris.debug.runWithoutBreakpoints to record every run.');
        }),
        vscode.debug.registerDebugAdapterTrackerFactory('iris', {
            createDebugAdapterTracker(session) {
                const { noDebug, program } = session.configuration;
                if (!noDebug || !program) { return undefined; }
                let stderr = '';
                runDiagCollection.clear();
                return {
                    onDidSendMessage(message) {
                        if (message.event === 'output' && message.body?.category === 'stderr') { stderr += message.body.output; }
                        if (message.event === 'exited' && message.body?.exitCode !== 0) { publishProblems(stderr, program); }
                    },
                };
            },
        }),
    );
}

export async function debugFile(target?: FileTarget, native?: boolean, stopOnEntry?: boolean): Promise<boolean> {
    const uri = targetUri(target);
    if (uri?.scheme !== 'file' || !uri.fsPath.endsWith('.iris')) {
        invalid('Open a saved .iris file first.');
        return false;
    }
    const settings = vscode.workspace.getConfiguration('iris', uri);
    const useNative = native ?? settings.get('debug.native', false);
    return vscode.debug.startDebugging(vscode.workspace.getWorkspaceFolder(uri), {
        type: 'iris', request: 'launch',
        name: `Debug ${path.basename(uri.fsPath)}${useNative ? ' (native)' : ''}`,
        program: uri.fsPath, native: useNative, stopOnEntry: stopOnEntry ?? settings.get('debug.stopOnEntry', false),
    });
}

export function functionLaunch(uri: vscode.Uri, name: string): vscode.DebugConfiguration {
    return {
        type: 'iris', request: 'launch', name: `Debug ${name}()`, program: uri.fsPath,
        entryFunction: name, native: false, stopOnEntry: true,
    };
}

export async function selectFunction(target: FileTarget, name: string | undefined, testsOnly: boolean) {
    const uri = await savedIrisFile(target);
    if (!uri) { return; }
    const doc = await vscode.workspace.openTextDocument(uri);
    const functions = discoverFunctions(doc.getText()).filter(fn => !testsOnly || fn.isTest);
    if (name && functions.some(fn => fn.name === name)) { return { uri, name }; }
    if (!functions.length) {
        void vscode.window.showInformationMessage(testsOnly ? 'No zero-argument test_* functions found.' : 'No zero-argument functions found.');
        return;
    }
    const pick = await vscode.window.showQuickPick(functions.map(fn => ({
        label: fn.name, description: `Line ${fn.line + 1}`,
    })), { title: testsOnly ? 'IRIS — Select Test' : 'IRIS — Debug Function' });
    if (pick) { return { uri, name: pick.label }; }
}

export async function debugFunction(target?: FileTarget, name?: string, testsOnly = false) {
    const fn = await selectFunction(target, name, testsOnly);
    if (fn) {
        return vscode.debug.startDebugging(vscode.workspace.getWorkspaceFolder(fn.uri), functionLaunch(fn.uri, fn.name));
    }
}
