import * as vscode from 'vscode';
import * as childProcess from 'child_process';
import * as path from 'path';
import { randomUUID } from 'crypto';
import { buildGlobalFlags, namedTestArgs } from './commands';
import { functionLaunch } from './debugAdapter';
import { discoverFunctions } from './discovery';
import { savedIrisFile } from './targets';

interface TestResult {
    code?: number;
    error?: string;
    cancelled?: boolean;
}

const excluded = /\/(?:target(?:[-_][^/]*)?|node_modules|iris_packages|\.git)\//;
const skipFolders = '**/{target,target-*,target_*,node_modules,iris_packages,.git}/**';

export class IrisTestController implements vscode.Disposable {
    private readonly controller = vscode.tests.createTestController('irisTests', 'IRIS Tests');
    private readonly subscriptions: vscode.Disposable[] = [];
    private readonly reads = new Map<string, symbol>();
    private scan?: Promise<void>;
    private disposed = false;

    constructor(
        private readonly getIrisExe: () => string,
        private readonly output: vscode.OutputChannel,
    ) {
        this.controller.resolveHandler = item => item?.uri ? this.discoverUri(item.uri) : this.discoverWorkspace();
        this.controller.refreshHandler = () => this.discoverWorkspace();

        const watcher = vscode.workspace.createFileSystemWatcher('**/*.iris');
        this.subscriptions.push(
            this.controller,
            this.controller.createRunProfile('Run', vscode.TestRunProfileKind.Run,
                (request, token) => this.execute(request, token, 'run'), true),
            this.controller.createRunProfile('Debug', vscode.TestRunProfileKind.Debug,
                (request, token) => this.execute(request, token, 'debug'), true),
            watcher,
            watcher.onDidCreate(uri => this.discoverUri(uri)),
            watcher.onDidChange(uri => this.discoverUri(uri)),
            watcher.onDidDelete(uri => {
                this.reads.delete(uri.toString());
                this.controller.items.delete(this.fileId(uri));
            }),
            vscode.workspace.onDidSaveTextDocument(doc => {
                if (doc.languageId === 'iris') { this.update(doc.uri, doc.getText()); }
            }),
        );
        // VS Code resolves the whole tree on demand. Opening a single IRIS
        // editor must not load the rest of the workspace into the LSP.
    }

    dispose(): void {
        this.disposed = true;
        this.reads.clear();
        for (const sub of this.subscriptions) { sub.dispose(); }
    }

    private fileId(uri: vscode.Uri): string { return 'file:' + uri.toString(); }

    private discoverWorkspace(): Promise<void> {
        return this.scan ??= this.scanFiles().finally(() => { this.scan = undefined; });
    }

    private async scanFiles(): Promise<void> {
        const uris = await vscode.workspace.findFiles('**/*.iris', skipFolders);
        if (this.disposed) { return; }
        const live = new Set(uris.map(uri => this.fileId(uri)));
        this.controller.items.forEach(item => {
            if (!live.has(item.id)) { this.controller.items.delete(item.id); }
        });
        // Bound IO and memory on large workspaces. No document-open events.
        for (let i = 0; i < uris.length && !this.disposed; i += 8) {
            await Promise.all(uris.slice(i, i + 8).map(uri => this.discoverUri(uri)));
        }
    }

    private async discoverUri(uri: vscode.Uri): Promise<void> {
        if (this.disposed || excluded.test(uri.path)) { return; }
        const key = uri.toString();
        const read = Symbol();
        this.reads.set(key, read);
        try {
            const bytes = await vscode.workspace.fs.readFile(uri);
            if (this.reads.get(key) === read) { this.update(uri, Buffer.from(bytes).toString('utf8')); }
        } catch (error) {
            if (this.reads.get(key) === read) {
                this.output.appendLine('IRIS test discovery failed for ' + uri.fsPath + ' — ' + String(error));
            }
        } finally {
            if (this.reads.get(key) === read) { this.reads.delete(key); }
        }
    }

    private update(uri: vscode.Uri, source: string): void {
        this.reads.delete(uri.toString());
        if (this.disposed || excluded.test(uri.path)) { return; }
        const id = this.fileId(uri);
        const functions = source.includes('test_') ? discoverFunctions(source).filter(fn => fn.isTest) : [];
        if (!functions.length) {
            this.controller.items.delete(id);
            return;
        }
        let file = this.controller.items.get(id);
        if (!file) {
            file = this.controller.createTestItem(id, path.basename(uri.fsPath), uri);
            file.description = vscode.workspace.asRelativePath(uri);
            this.controller.items.add(file);
        }
        const live = new Set<string>();
        for (const fn of functions) {
            const key = id + '::' + fn.name;
            live.add(key);
            let child = file.children.get(key);
            if (!child) {
                child = this.controller.createTestItem(key, fn.name, uri);
                file.children.add(child);
            }
            child.range = new vscode.Range(fn.line, fn.column, fn.line, fn.column + fn.name.length);
        }
        for (const [key] of file.children) {
            if (!live.has(key)) { file.children.delete(key); }
        }
    }

    private selectedTests(request: vscode.TestRunRequest): vscode.TestItem[] {
        const skip = new Set(request.exclude?.map(item => item.id));
        const selected = new Set<vscode.TestItem>();
        const visit = (item: vscode.TestItem): void => {
            if (skip.has(item.id) || (item.parent && skip.has(item.parent.id))) { return; }
            if (item.parent) { selected.add(item); }
            else { item.children.forEach(visit); }
        };
        (request.include ?? this.controller.items).forEach(visit);
        return [...selected];
    }

    private async execute(request: vscode.TestRunRequest, token: vscode.CancellationToken, mode: 'run' | 'debug'): Promise<void> {
        if (!request.include) { await this.discoverWorkspace(); }
        const run = this.controller.createTestRun(request);
        try {
            for (const item of this.selectedTests(request)) {
                if (token.isCancellationRequested || !item.uri) {
                    run.skipped(item);
                    continue;
                }
                const started = Date.now();
                run.started(item);
                try {
                    const uri = await savedIrisFile(item.uri);
                    if (!uri || token.isCancellationRequested) { run.skipped(item); continue; }
                    const write = (text: string) => run.appendOutput(text.replace(/\r?\n/g, '\r\n'), undefined, item);
                    const result = mode === 'debug'
                        ? await debugTest(uri, item.label, token, run, write)
                        : await this.runTest(uri, item.label, token, write);
                    const elapsed = Date.now() - started;
                    if (token.isCancellationRequested || result.cancelled) { run.skipped(item); }
                    else if (result.code === 0) { run.passed(item, elapsed); }
                    else {
                        const message = new vscode.TestMessage(result.error || 'IRIS exited with code ' + result.code);
                        if (item.range) { message.location = new vscode.Location(uri, item.range); }
                        if (result.code === undefined) { run.errored(item, message, elapsed); }
                        else { run.failed(item, message, elapsed); }
                    }
                } catch (error) {
                    run.errored(item, new vscode.TestMessage(String(error)));
                }
            }
        } finally {
            run.end();
        }
    }

    private async runTest(uri: vscode.Uri, name: string, token: vscode.CancellationToken, write: (text: string) => void): Promise<TestResult> {
        const flags = buildGlobalFlags(vscode.workspace.getConfiguration('iris', uri));
        const exe = this.getIrisExe();
        const args = await namedTestArgs(exe, uri.fsPath, name);
        if (token.isCancellationRequested) { return { cancelled: true }; }
        return new Promise(resolve => {
            const proc = childProcess.spawn(exe, [...flags, ...args, '--no-color'],
                { cwd: path.dirname(uri.fsPath), shell: false, windowsHide: true });
            let output = '';
            for (const stream of [proc.stdout, proc.stderr]) {
                stream.setEncoding('utf8').on('data', (text: string) => { output += text; write(text); });
            }
            const cancel = token.onCancellationRequested(() => proc.kill());
            proc.on('error', error => resolve({ error: error.message }));
            proc.on('close', code => {
                cancel.dispose();
                // The CLI filter is a substring. A run of test_ab alone cannot
                // establish the result of a renamed or deleted test_a.
                const exact = output.split(/\r?\n/).find(line => line.trimStart().startsWith('test ' + name + ' ... '));
                if (!exact) { resolve({ error: output || 'No result for ' + name }); }
                else if (exact.includes(' ... PASS ')) { resolve({ code: 0 }); }
                else { resolve({ code: code || 1, error: output }); }
            });
        });
    }
}

/** Keep one debug run open until its own adapter reports termination. */
export async function debugTest(uri: vscode.Uri, name: string, token: vscode.CancellationToken,
    run: vscode.TestRun, write: (text: string) => void): Promise<TestResult> {
    const id = randomUUID();
    let session: vscode.DebugSession | undefined;
    let code: number | undefined;
    let stderr = '';
    let finish!: (result: TestResult) => void;
    const completed = new Promise<TestResult>(resolve => { finish = resolve; });
    const tracker = vscode.debug.registerDebugAdapterTrackerFactory('iris', {
        createDebugAdapterTracker(candidate) {
            if (candidate.configuration.irisTestId !== id) { return; }
            session = candidate;
            return {
                onDidSendMessage(message) {
                    if (message.type !== 'event') { return; }
                    if (message.event === 'exited') { code = message.body?.exitCode; }
                    if (message.event === 'output' && typeof message.body?.output === 'string') {
                        write(message.body.output);
                        if (message.body.category === 'stderr') { stderr += message.body.output; }
                    }
                },
                onError(error) { finish({ error: error.message }); },
            };
        },
    });
    const terminated = vscode.debug.onDidTerminateDebugSession(ended => {
        if (ended.configuration.irisTestId !== id) { return; }
        if (code === undefined && !stderr) {
            write('Session ended without an exit status. Continue to completion with an updated IRIS compiler.\n');
            finish({ cancelled: true });
        } else { finish({ code, error: stderr }); }
    });
    const cancel = token.onCancellationRequested(() => {
        if (session) { void vscode.debug.stopDebugging(session); }
        finish({ cancelled: true });
    });
    try {
        const config = { ...functionLaunch(uri, name), irisTestId: id };
        const started = await vscode.debug.startDebugging(vscode.workspace.getWorkspaceFolder(uri), config, { testRun: run });
        if (!started) { return { error: 'IRIS could not start the test debugger.' }; }
        if (token.isCancellationRequested && session) { await vscode.debug.stopDebugging(session); }
        return await completed;
    } finally {
        cancel.dispose();
        terminated.dispose();
        tracker.dispose();
    }
}
